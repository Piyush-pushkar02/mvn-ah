//! Persisted per-project history for the progress bars.
//!
//! One small line-based file per project (keyed by canonical cwd) under
//! `$MVN_AH_CACHE_DIR`, else `$XDG_CACHE_HOME/mvn-ah`, else `~/.cache/mvn-ah`.
//!
//! ```text
//! # mvn-ah history v2
//! @@ -DskipTests clean install        <- sorted Maven args
//! updated 1764480000
//! module sample-core
//! goal 0.043 - clean:clean            <- secs, tests (or -), goal name
//! goal 0.912 40 surefire:test
//! class 0.800 40 com.foo.BarTest      <- v2: per-class wall time, tests
//! run 130.5                            <- v2: last successful run (secs) ...
//! runmod sample-core                   <-      ... and the modules it built
//! ```
//! v1 files (no `class`/`run` lines) are read as-is.
//! ```text
//! ```
//! All write failures are silent.

use crate::progress::{ClassRec, GoalRec, ModuleRec};
use std::path::{Path, PathBuf};

const MAX_SECTIONS: usize = 8;

/// The last successful run with this exact argument list.
#[derive(Clone, Debug, PartialEq)]
pub struct RunInfo {
    pub secs: f64,
    pub modules: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub key: String,
    pub updated: u64,
    pub modules: Vec<ModuleRec>,
    pub run: Option<RunInfo>,
    /// Java version of the last run (v2+).
    pub java: Option<String>,
}

pub fn cache_dir() -> Option<PathBuf> {
    let nonempty = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(d) = nonempty("MVN_AH_CACHE_DIR") {
        return Some(PathBuf::from(d));
    }
    if let Some(d) = nonempty("XDG_CACHE_HOME") {
        return Some(PathBuf::from(d).join("mvn-ah"));
    }
    nonempty("HOME").map(|h| PathBuf::from(h).join(".cache").join("mvn-ah"))
}

/// The full arg list, sorted: order-insensitive and robust.
pub fn args_key(args: &[String]) -> String {
    let mut v: Vec<String> = args.iter().map(|a| a.replace(['\n', '\r'], " ")).collect();
    v.sort();
    v.join(" ")
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn project_file(cwd: &Path) -> Option<PathBuf> {
    let canon = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let base = canon
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".into());
    let base: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let hash = fnv(&canon.to_string_lossy());
    Some(cache_dir()?.join(format!("{base}-{hash:016x}.hist")))
}

pub fn parse(text: &str) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    for line in text.lines() {
        if let Some(k) = line.strip_prefix("@@ ") {
            out.push(Section {
                key: k.to_string(),
                updated: 0,
                modules: Vec::new(),
                run: None,
                java: None,
            });
        } else if let Some(s) = out.last_mut() {
            if let Some(u) = line.strip_prefix("updated ") {
                s.updated = u.trim().parse().unwrap_or(0);
            } else if let Some(j) = line.strip_prefix("java ") {
                s.java = Some(j.trim().to_string());
            } else if let Some(m) = line.strip_prefix("module ") {
                s.modules.push(ModuleRec {
                    key: m.to_string(),
                    goals: Vec::new(),
                    classes: Vec::new(),
                });
            } else if let Some(r) = line.strip_prefix("run ") {
                if let Ok(secs) = r.trim().parse::<f64>() {
                    s.run = Some(RunInfo {
                        secs,
                        modules: Vec::new(),
                    });
                }
            } else if let Some(n) = line.strip_prefix("runmod ") {
                if let Some(r) = &mut s.run {
                    r.modules.push(n.to_string());
                }
            } else if let Some(c) = line.strip_prefix("class ") {
                let mut it = c.splitn(3, ' ');
                if let (Some(secs), Some(tests), Some(name)) = (it.next(), it.next(), it.next()) {
                    if let (Ok(secs), Ok(tests), Some(m)) = (
                        secs.parse::<f64>(),
                        tests.parse::<u32>(),
                        s.modules.last_mut(),
                    ) {
                        m.classes.push(ClassRec {
                            name: name.to_string(),
                            secs,
                            tests,
                        });
                    }
                }
            } else if let Some(g) = line.strip_prefix("goal ") {
                let mut it = g.splitn(3, ' ');
                let (Some(secs), Some(tests), Some(name)) = (it.next(), it.next(), it.next())
                else {
                    continue;
                };
                let Ok(secs) = secs.parse::<f64>() else {
                    continue;
                };
                if let Some(m) = s.modules.last_mut() {
                    m.goals.push(GoalRec {
                        name: name.to_string(),
                        secs,
                        tests: tests.parse().ok(),
                    });
                }
            }
        }
    }
    out
}

pub fn serialize(sections: &[Section]) -> String {
    let mut s = String::from("# mvn-ah history v2\n");
    for sec in sections {
        s.push_str(&format!("@@ {}\nupdated {}\n", sec.key, sec.updated));
        if let Some(j) = &sec.java {
            s.push_str(&format!("java {j}\n"));
        }
        if let Some(r) = &sec.run {
            s.push_str(&format!("run {:.3}\n", r.secs));
            for m in &r.modules {
                s.push_str(&format!("runmod {m}\n"));
            }
        }
        for m in &sec.modules {
            s.push_str(&format!("module {}\n", m.key));
            for g in &m.goals {
                let t = g.tests.map(|t| t.to_string()).unwrap_or_else(|| "-".into());
                s.push_str(&format!("goal {:.3} {} {}\n", g.secs, t, g.name));
            }
            for c in &m.classes {
                s.push_str(&format!("class {:.3} {} {}\n", c.secs, c.tests, c.name));
            }
        }
    }
    s
}

/// Replace/insert only the modules that completed successfully; keep the rest.
pub fn merge_history(old: &[ModuleRec], completed: &[ModuleRec]) -> Vec<ModuleRec> {
    let mut out: Vec<ModuleRec> = old.to_vec();
    for m in completed {
        match out.iter_mut().find(|o| o.key == m.key) {
            Some(slot) => *slot = m.clone(),
            None => out.push(m.clone()),
        }
    }
    out
}

fn read_sections(path: &Path) -> Vec<Section> {
    std::fs::read_to_string(path)
        .map(|t| parse(&t))
        .unwrap_or_default()
}

/// Exact key, else the most recent section for the project.
pub fn load(path: &Path, key: &str) -> Vec<ModuleRec> {
    let secs = read_sections(path);
    secs.iter()
        .find(|s| s.key == key)
        .or_else(|| secs.iter().max_by_key(|s| s.updated))
        .map(|s| s.modules.clone())
        .unwrap_or_default()
}

/// The section for exactly this argument list (no fallback).
pub fn load_exact(path: &Path, key: &str) -> Option<Section> {
    read_sections(path).into_iter().find(|s| s.key == key)
}

/// `run` is passed only for a successful run; otherwise the previous one is kept.
pub fn save(
    path: &Path,
    key: &str,
    completed: &[ModuleRec],
    run: Option<RunInfo>,
    java: Option<String>,
) {
    if completed.is_empty() && run.is_none() && java.is_none() {
        return;
    }
    let prev = read_sections(path).into_iter().find(|s| s.key == key);
    let prev_run = prev.as_ref().and_then(|s| s.run.clone());
    let prev_java = prev.and_then(|s| s.java);
    let mut secs = read_sections(path);
    let base = secs
        .iter()
        .find(|s| s.key == key)
        .or_else(|| secs.iter().max_by_key(|s| s.updated))
        .map(|s| s.modules.clone())
        .unwrap_or_default();
    let updated = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    secs.retain(|s| s.key != key);
    secs.insert(
        0,
        Section {
            key: key.to_string(),
            updated,
            modules: merge_history(&base, completed),
            run: run.or(prev_run),
            java: java.or(prev_java),
        },
    );
    secs.truncate(MAX_SECTIONS);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, serialize(&secs)).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(key: &str, secs: f64) -> ModuleRec {
        ModuleRec {
            key: key.into(),
            goals: vec![
                GoalRec {
                    name: "exec:exec (build ui)".into(),
                    secs,
                    tests: None,
                },
                GoalRec {
                    name: "surefire:test".into(),
                    secs: 1.5,
                    tests: Some(40),
                },
            ],
            classes: vec![ClassRec {
                name: "com.foo.BarTest".into(),
                secs: 1.25,
                tests: 40,
            }],
        }
    }

    #[test]
    fn roundtrip_with_spaces() {
        let s = vec![Section {
            key: "-DskipTests clean install".into(),
            updated: 5,
            modules: vec![m("Sample Parent", 0.25), m("core", 2.0)],
            java: Some("25.0.2".into()),
            run: Some(RunInfo {
                secs: 12.5,
                modules: vec!["Sample Parent".into(), "core".into()],
            }),
        }];
        assert_eq!(parse(&serialize(&s)), s);
    }

    #[test]
    fn key_is_sorted_args() {
        let a = args_key(&["clean".into(), "install".into(), "-DskipTests".into()]);
        let b = args_key(&["install".into(), "-DskipTests".into(), "clean".into()]);
        assert_eq!(a, b);
    }

    #[test]
    fn merge_replaces_only_completed() {
        let old = vec![m("A", 1.0), m("B", 2.0)];
        let merged = merge_history(&old, &[m("B", 9.0), m("C", 3.0)]);
        assert_eq!(merged[0], m("A", 1.0));
        assert_eq!(merged[1], m("B", 9.0));
        assert_eq!(merged[2], m("C", 3.0));
    }

    #[test]
    fn save_load_fallback_and_empty_noop() {
        let dir = std::env::temp_dir().join(format!("mvn-ah-cache-test-{}", std::process::id()));
        let f = dir.join("p.hist");
        save(&f, "k1", &[m("A", 1.0)], None, None);
        assert_eq!(load(&f, "k1"), vec![m("A", 1.0)]);
        // different key falls back to the most recent section
        assert_eq!(load(&f, "other"), vec![m("A", 1.0)]);
        // a run with no completed module must not wipe anything
        save(&f, "k1", &[], None, None);
        assert_eq!(load(&f, "k1"), vec![m("A", 1.0)]);
        // a v1 file (no class/run lines) still loads
        std::fs::write(
            &f,
            "# mvn-ah history v1\n@@ k\nupdated 1\nmodule A\ngoal 1.000 - x:y\n",
        )
        .unwrap();
        assert_eq!(load(&f, "k")[0].goals.len(), 1);
        assert!(load_exact(&f, "k").unwrap().run.is_none());
        // a failed run keeps the previous successful run info
        save(
            &f,
            "k",
            &[m("B", 1.0)],
            Some(RunInfo {
                secs: 9.0,
                modules: vec!["A".into()],
            }),
            Some("25.0.2".into()),
        );
        assert_eq!(load_exact(&f, "k").unwrap().java.as_deref(), Some("25.0.2"));
        save(&f, "k", &[m("B", 2.0)], None, None);
        assert_eq!(load_exact(&f, "k").unwrap().run.unwrap().secs, 9.0);
        // garbage file does not panic
        std::fs::write(&f, "\u{0}garbage\nmodule x\ngoal bad\n").unwrap();
        let _ = load(&f, "k1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
