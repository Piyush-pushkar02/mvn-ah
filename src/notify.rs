//! Desktop notification + terminal bell for long builds.

use std::process::{Command, Stdio};

/// Make a string safe inside an AppleScript double-quoted literal: control
/// characters are dropped, `\` and `"` escaped.
pub fn escape_applescript(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars().filter(|c| !c.is_control()) {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

pub fn applescript(title: &str, subtitle: &str, body: &str) -> String {
    format!(
        "display notification \"{}\" with title \"{}\" subtitle \"{}\"",
        escape_applescript(body),
        escape_applescript(title),
        escape_applescript(subtitle)
    )
}

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

/// Program + args that raise the notification on this OS (None: bell only).
pub fn command(title: &str, subtitle: &str, body: &str) -> Option<(String, Vec<String>)> {
    if cfg!(target_os = "macos") {
        return Some((
            "osascript".into(),
            vec!["-e".into(), applescript(title, subtitle, body)],
        ));
    }
    if cfg!(target_os = "linux") && on_path("notify-send") {
        let clean = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
        return Some((
            "notify-send".into(),
            vec![clean(title), clean(&format!("{subtitle}\n{body}"))],
        ));
    }
    None
}

pub fn should_notify(
    secs: f64,
    threshold: f64,
    tty: bool,
    enabled: bool,
    interrupted: bool,
) -> bool {
    enabled && tty && !interrupted && threshold >= 0.0 && secs >= threshold
}

/// Fire and forget; never blocks, errors ignored.
pub fn spawn(cmd: (String, Vec<String>)) {
    let _ = Command::new(cmd.0)
        .args(cmd.1)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_blocks_injection() {
        let evil = "x\" & do shell script \"rm -rf ~\" & \"\\ \n\t\u{7}";
        let s = applescript("t", "s", evil);
        // every quote inside the body is escaped
        let body = &s["display notification \"".len()..s.find("\" with title").unwrap()];
        let mut prev_backslashes = 0;
        for c in body.chars() {
            if c == '"' {
                assert_eq!(prev_backslashes % 2, 1, "unescaped quote in {body}");
            }
            prev_backslashes = if c == '\\' { prev_backslashes + 1 } else { 0 };
        }
        assert!(!s.contains('\n') && !s.contains('\u{7}'));
        assert!(
            s.starts_with("display notification \"")
                && s.contains("with title \"t\" subtitle \"s\"")
        );
    }

    #[test]
    fn decision() {
        assert!(should_notify(61.0, 60.0, true, true, false));
        assert!(!should_notify(59.0, 60.0, true, true, false));
        assert!(!should_notify(99.0, 60.0, false, true, false), "non-tty");
        assert!(!should_notify(99.0, 60.0, true, false, false), "disabled");
        assert!(!should_notify(99.0, 60.0, true, true, true), "interrupted");
    }

    #[test]
    fn macos_command_shape() {
        if cfg!(target_os = "macos") {
            let (p, a) = command("mvn-ah: BUILD SUCCESS", "proj · 3m 12s", "120 passed").unwrap();
            assert_eq!(p, "osascript");
            assert_eq!(a[0], "-e");
            assert!(
                a[1].contains("with title \"mvn-ah: BUILD SUCCESS\" subtitle \"proj · 3m 12s\"")
            );
        }
    }
}
