//! Which Maven and Java are actually running (parsed from `mvn -v`).

use regex::Regex;

#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeInfo {
    pub maven: String,
    pub java: String,
    pub vendor: String,
    pub runtime: String,
}

pub fn parse_version_output(text: &str) -> Option<RuntimeInfo> {
    let maven = Regex::new(r"(?m)^Apache Maven (\S+)")
        .unwrap()
        .captures(text)?[1]
        .to_string();
    let j = Regex::new(r"(?m)^Java version: ([^,]+), vendor: (.+?), runtime: (.+?)\s*$")
        .unwrap()
        .captures(text)?;
    Some(RuntimeInfo {
        maven,
        java: j[1].to_string(),
        vendor: j[2].to_string(),
        runtime: j[3].to_string(),
    })
}

fn shorten_home(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && path.starts_with(&format!("{h}/")) => {
            format!("~{}", &path[h.len()..])
        }
        _ => path.to_string(),
    }
}

/// `Maven 3.9.11 · Java 27.0.1.1 (Homebrew)`
pub fn summary(r: &RuntimeInfo) -> String {
    format!("Maven {} · Java {} ({})", r.maven, r.java, r.vendor)
}

pub fn java_path(r: &RuntimeInfo) -> String {
    shorten_home(&r.runtime)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mvn_dash_v() {
        let out = "Apache Maven 3.9.11 (3e54c93a704957b63ee3494413a2b544fd3d825b)\nMaven home: /opt/homebrew/Cellar/maven/3.9.11/libexec\nJava version: 27.0.1.1, vendor: Homebrew, runtime: /opt/homebrew/Cellar/openjdk/27.0.1.1/libexec/openjdk.jdk/Contents/Home\nDefault locale: en_IN\n";
        let r = parse_version_output(out).unwrap();
        assert_eq!(summary(&r), "Maven 3.9.11 · Java 27.0.1.1 (Homebrew)");
        assert!(r.runtime.ends_with("Contents/Home"));
        assert!(parse_version_output("garbage").is_none());
    }
}
