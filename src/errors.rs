//! Final-error rendering and hints for well-known failures (pure).

use regex::Regex;
use std::sync::OnceLock;

struct Pats {
    goal: Regex,
    goal_no_plugin: Regex,
    help_suffix: Regex,
    summary_row: Regex,
    wrong_release: Regex,
}

fn pats() -> &'static Pats {
    static P: OnceLock<Pats> = OnceLock::new();
    P.get_or_init(|| Pats {
        goal: Regex::new(r"^Failed to execute goal (\S+) \((.*?)\) on project (\S+): ?(.*)$")
            .unwrap(),
        goal_no_plugin: Regex::new(r"^Failed to execute goal on project (\S+): ?(.*)$").unwrap(),
        help_suffix: Regex::new(r"\s*-> \[Help \d+\]\s*$").unwrap(),
        summary_row: Regex::new(r"\.{2,} (SUCCESS|FAILURE|SKIPPED)").unwrap(),
        wrong_release: Regex::new(
            r"(?i)(?:release version|target release:?|source release:?)\s+(\d+)",
        )
        .unwrap(),
    })
}

/// Maven's "re-run with -e / -X / [Help 1]" boilerplate.
fn is_boilerplate(t: &str) -> bool {
    t.starts_with("To see the full stack trace")
        || t.starts_with("Re-run Maven using")
        || t.starts_with("For more information about the errors")
        || t.starts_with("After correcting the problems")
        || t.starts_with("See dump files")
        || t.starts_with("[Help ")
        || t.starts_with("-> [Help")
}

/// Maven's banner / summary lines that are never an error message.
fn is_report_noise(t: &str) -> bool {
    let t = t.trim();
    t.is_empty()
        || t.chars().all(|c| c == '-')
        || t.starts_with("BUILD ")
        || t.starts_with("Total time:")
        || t.starts_with("Finished at:")
        || t.starts_with("Reactor Summary")
        || pats().summary_row.is_match(t)
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(20);
    let mut out = Vec::new();
    let mut cur = String::new();
    for w in text.split_whitespace() {
        if !cur.is_empty() && cur.chars().count() + 1 + w.chars().count() > width {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(w);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Short `plugin:goal` from `org.apache.maven.plugins:maven-compiler-plugin:3.13.0:compile`.
pub fn short_goal(coords: &str) -> String {
    let parts: Vec<&str> = coords.split(':').collect();
    if parts.len() >= 3 {
        let goal = parts[parts.len() - 1];
        let plugin = crate::parser::short_plugin(parts[parts.len() - 3]);
        format!("{plugin}:{goal}")
    } else {
        coords.to_string()
    }
}

/// Collapse `Compilation failure: Compilation failure:`.
fn tidy_message(m: &str) -> String {
    let mut m = m.trim().to_string();
    while let Some(rest) = m.strip_prefix("Compilation failure: Compilation failure:") {
        m = format!("Compilation failure:{rest}");
    }
    m
}

/// Render Maven's final error block (or the pre-build `[ERROR]` lines).
/// Lines are plain; message lines carry two extra leading spaces.
/// Returns an empty vec when there is nothing structured.
pub fn format_final(source: &[String], args: &str, width: usize) -> Vec<String> {
    let p = pats();
    let mut cleaned: Vec<String> = Vec::new();
    let mut resume: Option<String> = None;
    for l in source {
        let mut t = p.help_suffix.replace(l.trim_end(), "").to_string();
        while let Some(r) = t.strip_prefix("[ERROR] ") {
            t = r.to_string();
        }
        let tt = t.trim();
        if is_boilerplate(tt) {
            continue;
        }
        if let Some(rf) = tt.strip_prefix("mvn <args>") {
            resume = Some(format!("Resume with: mvn-ah {args} {}", rf.trim()).replace("  ", " "));
            continue;
        }
        if is_report_noise(tt) && !tt.is_empty() {
            continue;
        }
        if tt.is_empty() && cleaned.last().map(|p| p.trim().is_empty()).unwrap_or(true) {
            continue;
        }
        cleaned.push(t);
    }
    while cleaned.last().map(|p| p.trim().is_empty()).unwrap_or(false) {
        cleaned.pop();
    }

    let mut out: Vec<String> = Vec::new();
    let mut consumed_head = false;
    for (i, l) in cleaned.iter().enumerate() {
        if !consumed_head {
            let t = l.trim();
            let (head, msg) = if let Some(c) = p.goal.captures(t) {
                (
                    Some(format!("{} failed in {}", short_goal(&c[1]), &c[3])),
                    tidy_message(&c[4]),
                )
            } else if let Some(c) = p.goal_no_plugin.captures(t) {
                (
                    Some(format!("build failed in {}", &c[1])),
                    tidy_message(&c[2]),
                )
            } else {
                (None, String::new())
            };
            if let Some(h) = head {
                consumed_head = true;
                out.push(h);
                for w in wrap(&msg, width.saturating_sub(6)) {
                    out.push(format!("  {w}"));
                }
                let _ = i;
                continue;
            }
        }
        if consumed_head {
            out.push(format!("  {}", l.trim()));
        } else {
            // Not wrapped: long paths would be split into unreadable pieces.
            out.push(l.trim_end().to_string());
        }
    }
    if out.is_empty() {
        return out;
    }
    if let Some(r) = resume {
        out.push(r);
    }
    out
}

/// The last `n` meaningful raw lines: reactor summary rows, rules, banners,
/// `Total time` / `Finished at`, empty `[INFO]`/`[ERROR]` lines and help
/// boilerplate are dropped first; `[ERROR]` lines are preferred when present.
pub fn clean_tail(lines: &[String], n: usize) -> Vec<String> {
    let strip = |l: &str| -> String {
        for pre in [
            "[INFO] ",
            "[WARNING] ",
            "[ERROR] ",
            "[INFO]",
            "[WARNING]",
            "[ERROR]",
        ] {
            if let Some(r) = l.strip_prefix(pre) {
                return r.to_string();
            }
        }
        l.to_string()
    };
    let kept: Vec<&String> = lines
        .iter()
        .filter(|l| {
            let s = strip(l);
            let t = s.trim();
            !is_report_noise(t) && !is_boilerplate(t) && !t.starts_with("mvn <args>")
        })
        .collect();
    let errs: Vec<&&String> = kept.iter().filter(|l| l.starts_with("[ERROR]")).collect();
    let chosen: Vec<&String> = if errs.is_empty() {
        kept
    } else {
        errs.into_iter().copied().collect()
    };
    let skip = chosen.len().saturating_sub(n);
    chosen.into_iter().skip(skip).cloned().collect()
}

pub struct HintCtx {
    pub java: Option<String>,
    pub java_home_set: bool,
    pub offline: bool,
}

fn java_txt(c: &HintCtx) -> String {
    c.java
        .as_ref()
        .map(|j| format!("Java {j}"))
        .unwrap_or_else(|| "this JDK".to_string())
}

/// One-line hint for a well-known failure; `None` when unsure.
pub fn hint(text: &str, c: &HintCtx) -> Option<String> {
    let l = text.to_lowercase();
    let home = if c.java_home_set {
        ""
    } else {
        " JAVA_HOME is not set."
    };
    if l.contains("com.sun.tools.javac.tree.endpostable")
        || (l.contains("nosuchfielderror") && l.contains("com.sun.tools.javac"))
        || l.contains("exceptionininitializererror: com.sun.tools.javac")
        || (l.contains("unable to make field") && l.contains("com.sun.tools.javac"))
        || l.contains("class lombok.javac")
    {
        return Some(format!(
            "An annotation processor (usually Lombok) does not support this JDK ({}). Check JAVA_HOME / use the JDK this project targets, or upgrade Lombok.{home}",
            java_txt(c)
        ));
    }
    if l.contains("release version") && l.contains("not supported")
        || l.contains("invalid target release")
        || l.contains("invalid source release")
    {
        let n = pats()
            .wrong_release
            .captures(text)
            .map(|m| m[1].to_string())
            .map(|n| format!(" ({n})"))
            .unwrap_or_default();
        return Some(format!(
            "This JDK ({}) is older than the project's target{n}. Check JAVA_HOME.{home}",
            java_txt(c)
        ));
    }
    if l.contains("class file has wrong version") || l.contains("unsupportedclassversionerror") {
        return Some(format!(
            "A dependency or plugin needs a newer JDK than the one running Maven ({}). Check JAVA_HOME.{home}",
            java_txt(c)
        ));
    }
    let auth = l.contains(" 401")
        || l.contains(" 403")
        || l.contains("unauthorized")
        || l.contains("not authorized")
        || l.contains("forbidden");
    let missing = l.contains("could not resolve dependencies")
        || l.contains("could not find artifact")
        || l.contains("failed to read artifact descriptor")
        || l.contains("could not transfer artifact");
    if auth && (missing || l.contains("repository")) {
        return Some(
            "Repository credentials may have expired (e.g. a private-repository token); refresh them and retry.".to_string(),
        );
    }
    if missing {
        let off = if c.offline {
            " -o was passed: artifacts missing from ~/.m2 cannot be downloaded; rerun without -o."
        } else {
            ""
        };
        return Some(format!(
            "A dependency could not be resolved: check its version, the repository settings and your network.{off}"
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn real_world_goal_failure_is_structured() {
        let src = v(&[
            "Failed to execute goal org.apache.maven.plugins:maven-compiler-plugin:3.13.0:compile (default-compile) on project acme-auth-models: Fatal error compiling: java.lang.ExceptionInInitializerError: com.sun.tools.javac.tree.EndPosTable -> [Help 1]",
            "",
            "To see the full stack trace of the errors, re-run Maven with the -e switch.",
            "Re-run Maven using the -X switch to enable full debug logging.",
            "",
            "For more information about the errors and possible solutions, please read the following articles:",
            "[Help 1] http://cwiki.apache.org/confluence/display/MAVEN/MojoExecutionException",
        ]);
        let out = format_final(&src, "clean install", 140);
        assert_eq!(
            out,
            vec![
                "compiler:compile failed in acme-auth-models",
                "  Fatal error compiling: java.lang.ExceptionInInitializerError: com.sun.tools.javac.tree.EndPosTable",
            ]
        );
    }

    #[test]
    fn resume_uses_real_args_and_compile_errors_are_kept() {
        let src = v(&[
            "Failed to execute goal org.apache.maven.plugins:maven-compiler-plugin:3.13.0:compile (default-compile) on project sample-util: Compilation failure: Compilation failure: ",
            "/p/Broken.java:[2,31] incompatible types",
            "  symbol:   method undefinedCall()",
            "-> [Help 1]",
            "",
            "After correcting the problems, you can resume the build with the command",
            "  mvn <args> -rf :sample-util",
        ]);
        let out = format_final(&src, "clean install", 100);
        assert_eq!(out[0], "compiler:compile failed in sample-util");
        assert_eq!(out[1], "  Compilation failure:");
        assert!(out.contains(&"  /p/Broken.java:[2,31] incompatible types".to_string()));
        assert!(out.contains(&"  symbol:   method undefinedCall()".to_string()));
        assert_eq!(
            out.last().unwrap(),
            "Resume with: mvn-ah clean install -rf :sample-util"
        );
        assert!(!out.iter().any(|l| l.contains("Help")));
    }

    #[test]
    fn other_error_shapes_are_structured() {
        let o = format_final(&v(&["Failed to execute goal on project app: Could not resolve dependencies for project g:app:jar:1: Could not find artifact g:lib:jar:9 in central -> [Help 1]"]), "", 80);
        assert_eq!(o[0], "build failed in app");
        assert!(o[1].contains("Could not resolve dependencies"));
        let o = format_final(
            &v(&[
                "The build could not read 1 project -> [Help 1]",
                "  The project g:a:1 (/p/pom.xml) has 1 error",
                "    Non-parseable POM /p/pom.xml: bad @ line 3, column 9 -> [Help 2]",
            ]),
            "",
            100,
        );
        assert!(o
            .iter()
            .any(|l| l.contains("The build could not read 1 project")));
        assert!(o
            .iter()
            .any(|l| l.contains("Non-parseable POM") && !l.contains("Help")));
        let o = format_final(&v(&["Unknown lifecycle phase \"foo\". You must specify a valid lifecycle phase or a goal in the format <plugin-prefix>:<goal> -> [Help 1]"]), "", 100);
        assert!(o[0].starts_with("Unknown lifecycle phase"));
        let o = format_final(&v(&["No plugin found for prefix 'x' in the current project and in the plugin groups [org.apache.maven.plugins] available from the repositories [central] -> [Help 1]"]), "", 200);
        assert!(o[0].starts_with("No plugin found for prefix"));
        assert!(format_final(&v(&["-> [Help 1]", ""]), "", 80).is_empty());
    }

    #[test]
    fn message_is_wrapped_not_truncated() {
        let long = format!(
            "Failed to execute goal a:b-plugin:1:go (x) on project p: {}",
            "word ".repeat(40)
        );
        let o = format_final(&v(&[&long]), "", 60);
        assert!(o.len() > 3 && o.iter().skip(1).all(|l| l.chars().count() <= 60));
        assert_eq!(
            o.iter()
                .skip(1)
                .map(|l| l.split_whitespace().count())
                .sum::<usize>(),
            40
        );
    }

    #[test]
    fn tail_skips_summary_and_banners() {
        let lines = v(&[
            "[INFO] A ........ FAILURE [  0.87 s]",
            "[INFO] ------------------------------------------------------------------------",
            "[INFO] BUILD FAILURE",
            "[INFO] Total time:  1.1 s",
            "[INFO] Finished at: x",
            "[INFO] ",
            "[ERROR] ",
            "some tool output",
            "[INFO] another line",
        ]);
        assert_eq!(
            clean_tail(&lines, 30),
            vec!["some tool output", "[INFO] another line"]
        );
        let with_err = v(&[
            "noise",
            "[ERROR] real problem",
            "[INFO] more",
            "[ERROR] second",
        ]);
        assert_eq!(
            clean_tail(&with_err, 30),
            vec!["[ERROR] real problem", "[ERROR] second"]
        );
        assert_eq!(clean_tail(&with_err, 1), vec!["[ERROR] second"]);
    }

    fn ctx(java: &str, home: bool, offline: bool) -> HintCtx {
        HintCtx {
            java: Some(java.into()),
            java_home_set: home,
            offline,
        }
    }

    #[test]
    fn hints() {
        let h = hint("Fatal error compiling: java.lang.ExceptionInInitializerError: com.sun.tools.javac.tree.EndPosTable", &ctx("27.0.1.1", false, false)).unwrap();
        assert!(
            h.contains("Lombok")
                && h.contains("Java 27.0.1.1")
                && h.contains("JAVA_HOME is not set"),
            "{h}"
        );
        assert!(hint("NoSuchFieldError: Class com.sun.tools.javac.tree.JCTree$JCImport does not have member field", &ctx("25", true, false)).unwrap().contains("Lombok"));
        assert!(hint(
            "class lombok.javac.apt.LombokProcessor",
            &ctx("25", true, false)
        )
        .is_some());
        let h = hint(
            "error: release version 21 not supported",
            &ctx("17.0.1", true, false),
        )
        .unwrap();
        assert!(h.contains("Java 17.0.1") && h.contains("(21)"), "{h}");
        assert!(hint("invalid target release: 25", &ctx("21", true, false))
            .unwrap()
            .contains("(25)"));
        assert!(hint(
            "java.lang.UnsupportedClassVersionError: x has been compiled by a more recent version",
            &ctx("17", true, false)
        )
        .unwrap()
        .contains("newer JDK"));
        let h = hint("Could not transfer artifact g:a:1 from/to private-repo (https://x): status code: 401, reason phrase: Unauthorized", &ctx("25", true, false)).unwrap();
        assert!(h.contains("credentials may have expired"), "{h}");
        let h = hint("Could not resolve dependencies for project p: Could not find artifact g:a:jar:1 in central", &ctx("25", true, true)).unwrap();
        assert!(h.contains("-o was passed"), "{h}");
        assert!(
            hint("Could not resolve dependencies", &ctx("25", true, false))
                .unwrap()
                .contains("could not be resolved")
        );
        assert!(hint("There are test failures.", &ctx("25", true, false)).is_none());
        assert!(hint("something unrelated", &ctx("25", true, false)).is_none());
    }
}
