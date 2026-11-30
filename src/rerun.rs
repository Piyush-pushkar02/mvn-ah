//! Builds the ready-to-paste "rerun only the failed tests" command.

#[derive(Clone, Debug, PartialEq)]
pub struct Failed {
    /// artifactId from the `---< group:artifact >---` banner.
    pub artifact: Option<String>,
    pub class: String,
    /// `None` when the method name cannot be recovered.
    pub method: Option<String>,
    pub failsafe: bool,
}

/// Split a surefire test name (`com.foo.BarTest.testX`, `...adds{int}[3]`,
/// `...method(int)`, or just a class for class-level errors) into
/// (simple class name, bare method name).
pub fn split_test_name(name: &str) -> (String, Option<String>) {
    let end = name.find(['(', '[', '{', ' ']).unwrap_or(name.len());
    let base = name[..end].trim_end_matches('.');
    let (head, last) = match base.rsplit_once('.') {
        Some((h, l)) => (h, l),
        None => ("", base),
    };
    let simple = |s: &str| s.rsplit('.').next().unwrap_or(s).to_string();
    let is_method = !head.is_empty()
        && !last.is_empty()
        && last
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        && last
            .chars()
            .next()
            .map(|c| c.is_lowercase() || c == '_')
            .unwrap_or(false);
    if is_method {
        (simple(head), Some(last.to_string()))
    } else {
        (simple(base), None)
    }
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=,@+%".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Shell-quoted, space-joined args (for display).
pub fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Args worth carrying into the rerun: profiles, -D properties (except test
/// selection), settings, file, offline. Goals/phases, -pl/-am/-rf are dropped.
fn carried(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let takes_value = |f: &str| a == f && i + 1 < args.len();
        if matches!(
            a.as_str(),
            "-pl" | "--projects" | "-rf" | "--resume-from" | "-T" | "--threads"
        ) {
            i += 2;
            continue;
        }
        if takes_value("-s")
            || takes_value("-f")
            || takes_value("-P")
            || takes_value("--settings")
            || takes_value("--file")
            || takes_value("--activate-profiles")
        {
            out.push(a.clone());
            out.push(args[i + 1].clone());
            i += 2;
            continue;
        }
        let keep = a.starts_with("-P")
            || a.starts_with("-s") && a.len() > 2 && !a.starts_with("-sa")
            || a.starts_with("-f") && a.len() > 2 && !a.starts_with("-fa")
            || a == "-o"
            || a == "--offline"
            || a.starts_with("--settings=")
            || (a.starts_with("-D")
                && !a.starts_with("-Dtest=")
                && a != "-Dtest"
                && !a.starts_with("-Dit.test")
                && !a.starts_with("-Dsurefire.failIfNoSpecifiedTests")
                && !a.starts_with("-Dfailsafe.failIfNoSpecifiedTests"));
        if keep {
            out.push(a.clone());
        }
        i += 1;
    }
    out
}

fn selector(failed: &[&Failed], with_methods: bool) -> String {
    let mut classes: Vec<(String, Vec<String>, bool)> = Vec::new();
    for f in failed {
        let pos = match classes.iter().position(|c| c.0 == f.class) {
            Some(p) => p,
            None => {
                classes.push((f.class.clone(), Vec::new(), false));
                classes.len() - 1
            }
        };
        match (&f.method, with_methods) {
            (Some(m), true) => {
                if !classes[pos].1.contains(m) {
                    classes[pos].1.push(m.clone());
                }
            }
            _ => classes[pos].2 = true, // whole class
        }
    }
    classes
        .iter()
        .map(|(c, ms, whole)| {
            if *whole || ms.is_empty() {
                c.clone()
            } else {
                format!("{c}#{}", ms.join("+"))
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// `None` when there is nothing to rerun.
pub fn command(user_args: &[String], failed: &[Failed]) -> Option<String> {
    if failed.is_empty() {
        return None;
    }
    let with_methods = failed.len() <= 15;
    let unit: Vec<&Failed> = failed.iter().filter(|f| !f.failsafe).collect();
    let it: Vec<&Failed> = failed.iter().filter(|f| f.failsafe).collect();

    let mut parts: Vec<String> = vec![
        "mvn-ah".into(),
        if it.is_empty() { "test" } else { "verify" }.into(),
    ];

    let mut arts: Vec<String> = Vec::new();
    for f in failed {
        if let Some(a) = &f.artifact {
            if !arts.contains(a) {
                arts.push(a.clone());
            }
        }
    }
    let all_known = failed.iter().all(|f| f.artifact.is_some());
    if all_known && !arts.is_empty() {
        parts.push("-pl".into());
        parts.push(
            arts.iter()
                .map(|a| format!(":{a}"))
                .collect::<Vec<_>>()
                .join(","),
        );
        let installed = user_args.iter().any(|a| a == "install" || a == "deploy");
        if !installed {
            // Upstream modules were only built in the reactor, not installed.
            parts.push("-am".into());
        }
    }
    parts.extend(carried(user_args).iter().map(|a| shell_quote(a)));
    if !unit.is_empty() {
        parts.push(format!(
            "-Dtest={}",
            shell_quote(&selector(&unit, with_methods))
        ));
        parts.push("-Dsurefire.failIfNoSpecifiedTests=false".into());
    }
    if !it.is_empty() {
        parts.push(format!(
            "-Dit.test={}",
            shell_quote(&selector(&it, with_methods))
        ));
        parts.push("-Dfailsafe.failIfNoSpecifiedTests=false".into());
        if unit.is_empty() {
            parts.push("-Dsurefire.failIfNoSpecifiedTests=false".into());
        }
    }
    Some(parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(art: &str, class: &str, m: Option<&str>) -> Failed {
        Failed {
            artifact: Some(art.into()),
            class: class.into(),
            method: m.map(|s| s.into()),
            failsafe: false,
        }
    }
    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn names_are_split() {
        assert_eq!(
            split_test_name("com.foo.BarTest.testX"),
            ("BarTest".into(), Some("testX".into()))
        );
        assert_eq!(
            split_test_name("com.foo.BarTest.adds{int}[3]"),
            ("BarTest".into(), Some("adds".into()))
        );
        assert_eq!(
            split_test_name("com.foo.BarTest.adds(int)"),
            ("BarTest".into(), Some("adds".into()))
        );
        assert_eq!(
            split_test_name("com.foo.BarTest.[1] foo bar"),
            ("BarTest".into(), None)
        );
        assert_eq!(split_test_name("com.foo.BarTest"), ("BarTest".into(), None));
        assert_eq!(
            split_test_name("com.foo.Outer$Inner.t1"),
            ("Outer$Inner".into(), Some("t1".into()))
        );
    }

    #[test]
    fn groups_methods_and_adds_am_without_install() {
        let failed = vec![
            f("core", "ATest", Some("m1")),
            f("core", "ATest", Some("m2")),
            f("core", "BTest", Some("m")),
        ];
        let c = command(&a(&["-Pci", "-DskipITs", "verify"]), &failed).unwrap();
        assert_eq!(
            c,
            "mvn-ah test -pl :core -am -Pci -DskipITs -Dtest='ATest#m1+m2,BTest#m' -Dsurefire.failIfNoSpecifiedTests=false"
        );
    }

    #[test]
    fn install_means_no_am_and_drops_clean_and_old_selection() {
        let failed = vec![f("util", "ATest", Some("m1"))];
        let c = command(
            &a(&[
                "clean",
                "install",
                "-Dtest=Foo",
                "-pl",
                ":x",
                "-T",
                "2",
                "-s",
                "my settings.xml",
                "-o",
            ]),
            &failed,
        )
        .unwrap();
        assert_eq!(
            c,
            "mvn-ah test -pl :util -s 'my settings.xml' -o -Dtest='ATest#m1' -Dsurefire.failIfNoSpecifiedTests=false"
        );
        assert!(!c.contains("-am") && !c.contains("clean") && !c.contains("-Dtest=Foo"));
    }

    #[test]
    fn unknown_method_falls_back_to_class_and_many_failures_list_classes() {
        let failed = vec![
            f("m", "ATest", None),
            f("m", "ATest", Some("x")),
            f("m", "BTest", Some("y")),
        ];
        let c = command(&a(&["install"]), &failed).unwrap();
        assert!(
            c.contains("-Dtest='ATest,BTest#y'") || c.contains("-Dtest=ATest,BTest#y"),
            "{c}"
        );
        let many: Vec<Failed> = (0..20)
            .map(|i| f("m", "ATest", Some(&format!("t{i}"))))
            .collect();
        let c = command(&a(&["install"]), &many).unwrap();
        assert!(c.contains("-Dtest=ATest ") && !c.contains('#'), "{c}");
    }

    #[test]
    fn multiple_modules_and_failsafe() {
        let mut it = f("b", "XIT", Some("go"));
        it.failsafe = true;
        let c = command(&a(&["verify"]), &[f("a", "ATest", Some("m")), it]).unwrap();
        assert!(c.starts_with("mvn-ah verify -pl :a,:b -am"), "{c}");
        assert!(
            c.contains("-Dtest='ATest#m'") && c.contains("-Dit.test='XIT#go'"),
            "{c}"
        );
        assert!(command(&a(&["test"]), &[]).is_none());
    }
}
