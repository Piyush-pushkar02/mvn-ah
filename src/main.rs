mod cache;
mod compare;
mod errors;
mod notify;
mod parser;
mod progress;
mod render;
mod rerun;
mod runner;
mod runtime;
mod stuck;

const HELP: &str = "\
mvn-ah - run Maven with compact, Homebrew-style progress output

USAGE
    mvn-ah [--ah-*] <any maven args>

Every other argument is passed to Maven untouched. mvn-ah prepends -B and
-Dstyle.color=never (unless you passed an equivalent) so output is parseable.
The complete raw Maven output is always written to a log file.

OWN FLAGS
    (default)         one line per module: where the time went + test counts;
                      failures printed immediately; live status + progress bars
    --ah-goals        compact per-goal view (one line per Maven goal)
    --ah-verbose      Maven's original output, unfiltered and in Maven's colours
                      (still logged, plus the mvn-ah summary at the end)
    --ah-raw          pure passthrough: no flags added, no formatting, no log
    --ah-help         show this help
    --ah-version      show the version

ENVIRONMENT
    MVN_AH_MVN          Maven executable (default: ./mvnw in cwd/ancestors, else mvn)
    MVN_AH_LOG          log file path (default: $TMPDIR/mvn-ah/<dir>-<timestamp>.log)
    MVN_AH_CACHE_DIR    history cache dir for the progress bars (default: ~/.cache/mvn-ah)
    MVN_AH_NO_BAR       set to 1 to turn the progress bars off
    MVN_AH_GOALS        set to 1 for --ah-goals
    MVN_AH_VERBOSE      set to 1 for --ah-verbose
    MVN_AH_STUCK_SECS   warn when a test class / goal runs or is silent this long
                        (0 = off; default: 3x its recorded time, else 120s)
    MVN_AH_NOTIFY       0 disables the bell + desktop notification after long builds
    MVN_AH_NOTIFY_SECS  build duration that triggers them (default 60)
    NO_COLOR            disable colour
    CLICOLOR_FORCE      force colour even when not a TTY
    TERM=dumb           no spinner / cursor control
";

fn main() {
    let mut raw = false;
    let (mut goals, mut verbose) = (false, false);
    let mut args: Vec<String> = Vec::new();
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--ah-help" => {
                print!("{HELP}");
                return;
            }
            "--ah-version" => {
                println!("mvn-ah {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--ah-raw" => raw = true,
            "--ah-goals" => goals = true,
            "--ah-verbose" => verbose = true,
            _ => args.push(a),
        }
    }
    let code = if raw || runner::wants_passthrough(&args) {
        runner::run_raw(&args)
    } else {
        runner::run(args, runner::Mode { goals, verbose })
    };
    std::process::exit(code);
}
