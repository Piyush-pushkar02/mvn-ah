# mvn-ah

A wrapper around Maven that replaces the wall of build output with a compact
summary: **one line per module** (where the time went, how many tests passed),
failures printed the moment they happen, progress bars while it runs, and a
short summary at the end. Nothing is lost: the complete raw Maven output is
always saved to a log file.

```
$ mvn-ah clean install
$ mvn clean install
Maven 3.9.11 · Java 25.0.2 (Eclipse Adoptium) · /Library/Java/JavaVirtualMachines/temurin-25.jdk/Co…
==> Building 14 modules
✔ [ 1/14] Acme Parent                         pom                                               0.1s
✔ [ 2/14] Acme Common Model             compile 4.3s · tests 19.8s · 397 passed · 6 skipped    24.9s
✔ [ 3/14] Acme Auth, Audit an…  compile 2.8s · tests 8.4s · 118 passed · 1 compiler warning    11.7s
✔ [ 4/14] Acme Natural Language Decoder Mod…  compile 3.1s · no tests                           3.6s
✔ [ 9/14] Acme Memory Client             compile 2.3s · tests 3.1s · 44 passed · shade 4.4s    10.3s
✘ com.acme.core.orders.OrderFlowTest.slowCallDoesNotBlock
    java.lang.AssertionError:
    Expecting actual:
      Duration.ofMillis(412)
    to be less than:
      Duration.ofMillis(100)
        at com.acme.core.orders.OrderFlowTest.slowCallDoesNotBlock(OrderFlowTest.java:88)
    … 8 more frames hidden (see full log)
✘ [12/14] Acme Core Engine      compile 9.1s · 1 failed · 2,005 passed · 12 skipped           1m 12s
==> Errors
  Failed tests (1)
    ✘ OrderFlowTest.slowCallDoesNotBlock:88 Expecting actual: ...
  surefire:test failed in acme-core
    There are test failures.
  Rerun failed: mvn-ah test -pl :acme-core -Dtest='OrderFlowTest#slowCallDoesNotBlock' -Dsurefire.failIfNoSpecifiedTests=false
  Resume with: mvn-ah clean install -rf :acme-core
==> BUILD FAILURE (exit 1)  2m 46s
    Modules     11 built · 1 failed · 2 skipped
    Tests       1 failed · 4,836 passed · 34 skipped
    Slowest tests
         15.8s  com.acme.core.orders.OrderFlowTest  (504 tests)
    Time        compile 41.2s · tests 3m 07s · package 7.7s · other 2.2s
    Warnings    74 (1 compiler · 73 plugin)
    Full log    /tmp/mvn-ah/project-20261130-041711.log
```

(Abridged. `shade 4.4s` is named because a non-test goal took 2s or more.)

## Requirements

- Maven: `mvn` on your `PATH`, or a `./mvnw` wrapper in the project (or any
  parent directory). `MVN_AH_MVN` overrides this.
- A terminal. On a TTY you get a live status line and progress bars; in CI or
  pipes you get plain lines only.
- To build from source: a Rust toolchain. Install it with one command from
  <https://rustup.rs> (`curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`).

## Install

**From source** (any macOS / Linux machine with Rust):

```
cargo install --path .
```

The binary lands in `~/.cargo/bin/mvn-ah`. Make sure `~/.cargo/bin` is on your
`PATH` (rustup normally adds it; otherwise add `export PATH="$HOME/.cargo/bin:$PATH"`
to your shell profile).

**Prebuilt macOS Apple-Silicon binary**, if one ships next to the source at
`bin/macos-arm64/mvn-ah`: copy it to a directory on your `PATH` and make it
executable:

```
cp bin/macos-arm64/mvn-ah ~/.local/bin/ && chmod +x ~/.local/bin/mvn-ah
xattr -d com.apple.quarantine ~/.local/bin/mvn-ah   # only if macOS blocks it
```

## Usage

Use it exactly like `mvn`: every argument is passed to Maven untouched.

```
mvn-ah clean install
mvn-ah verify -pl :my-module -am -DskipITs
mvn-ah test -Dtest=OrderFlowTest
mvn-ah --ah-goals clean install       # per-goal view
mvn-ah --ah-verbose clean install     # Maven's own output + mvn-ah summary
```

mvn-ah adds `-B` and `-Dstyle.color=never` so Maven's output can be parsed
(unless you passed equivalents) and exits with Maven's exit code.

| Mode | What you get |
|------|--------------|
| default | one line per module (time per phase, test counts), failures printed immediately, live status + progress bars on a TTY, summary |
| `--ah-goals` (`MVN_AH_GOALS=1`) | `==>` header per module and one `✔`/`✘` line per Maven goal |
| `--ah-verbose` (`MVN_AH_VERBOSE=1`) | Maven's original output, unfiltered and in Maven's colours; still logged, plus the mvn-ah summary at the end |
| `--ah-raw` | pure passthrough: nothing added, nothing parsed, no log |

Also `--ah-help` and `--ah-version`. `-v`, `--version`, `-h`, `--help`, `-X` and
`--debug` are passed through raw automatically.

## Environment variables

| Variable | Effect |
|----------|--------|
| `MVN_AH_MVN` | Maven executable to run (default: `./mvnw` in the cwd or a parent, else `mvn`) |
| `MVN_AH_LOG` | log file path (default `$TMPDIR/mvn-ah/<dir>-<UTC timestamp>.log`) |
| `MVN_AH_CACHE_DIR` | history directory (default `$XDG_CACHE_HOME/mvn-ah`, else `~/.cache/mvn-ah`) |
| `MVN_AH_NO_BAR` | `1` turns the progress bars off (single status line) |
| `MVN_AH_STUCK_SECS` | warn when a test class (or a silent goal) runs this long; `0` disables. Default: max(3x its recorded time, recorded + 30s), else 120s |
| `MVN_AH_NOTIFY` | `0` disables the bell and desktop notification |
| `MVN_AH_NOTIFY_SECS` | build duration that triggers them (default 60) |
| `MVN_AH_GOALS`, `MVN_AH_VERBOSE` | same as the flags |
| `NO_COLOR`, `CLICOLOR_FORCE`, `TERM=dumb` | honoured; `TERM=dumb` or a non-TTY means no spinner, bars or cursor codes |

## What it does

- **Live region (TTY only).** A status line (current goal, test counters, running
  test class) plus a module bar and an overall bar, redrawn in place and erased
  before every permanent line. On narrow terminals the bars move to their own
  lines. With `-T` only the overall bar is shown.
- **Progress history.** After each run mvn-ah records, per module, the goals with
  their wall times and test counts, so the next run's bars show real percentages
  (`1,204 / ~7,500 run`) and an ETA. The file is `<cache dir>/<project>-<hash>.hist`
  (one per project, one section per argument list). Only successfully built
  modules overwrite their record, so a failed or interrupted run never wipes good
  history. Delete the file to reset it.
- **Comparison.** A module line gets `tests 39.1s (was 21.4s)` when it changed by
  at least 30% and 3s versus the previous run with the same arguments, and
  `+12 tests` when the count changed. The summary adds `vs last run`.
- **Failures.** A failing test prints its message and a few stack frames,
  preferring your own packages over framework frames. `==> Errors` shows Maven's
  error as `plugin:goal failed in <module>`, a ready-to-paste
  `Rerun failed: …` command for just the failed tests, a `Resume with: … -rf`
  hint, and a `Hint:` for well-known problems (a JDK that Lombok does not
  support, wrong JDK for the project's target, repository auth, missing
  artifacts, `-o` with uncached artifacts).
- **Which Java.** A dim line shows what `mvn -v` reports, and notes when the JDK
  differs from the previous run or `JAVA_HOME` is unset.
- **Stuck tests.** A class running far longer than usual, or a goal printing
  nothing for a long time, turns the status line yellow and prints one
  `⚠ … has been running for …` line (also in CI logs).
- **Notification.** A build of 60s or more rings the terminal bell and shows a
  desktop notification (macOS `osascript`; Linux `notify-send` if installed;
  elsewhere the bell only). Never in non-TTY runs, with `--ah-raw`, or after
  Ctrl-C.

### Where files go

| What | Where |
|------|-------|
| full raw Maven log | `$TMPDIR/mvn-ah/<dir>-<timestamp>.log` (path printed in the summary) |
| history | `~/.cache/mvn-ah/` (or `$XDG_CACHE_HOME/mvn-ah`, `$MVN_AH_CACHE_DIR`) |

### Turning things off

`MVN_AH_NO_BAR=1` (bars), `MVN_AH_STUCK_SECS=0` (stuck warnings),
`MVN_AH_NOTIFY=0` (bell and notification), `--ah-verbose` / `--ah-raw`
(no reformatting). History is only used for display; deleting the cache
directory is always safe.

## Uninstall

```
cargo uninstall mvn-ah        # or delete the binary you copied
rm -rf ~/.cache/mvn-ah        # history; logs live in $TMPDIR/mvn-ah
```

## Known limitations

- Parallel builds (`-T`): lines from several modules interleave, so per-module
  detail is not attributed. mvn-ah prints a start line per module, the reactor
  table at the end, and only the overall bar. It degrades gracefully rather than
  failing.
- Verified against Maven 3.9.x with Surefire 3.x and JUnit 5. Maven 3.8 / 4,
  Failsafe and JUnit 4 output shapes are handled by tolerant parsing but not
  verified against real captures.
- Surefire forks (`-DforkCount`) and JUnit 5 parallel execution work; the live line
  says `N classes running`.
- Windows is not supported: the code looks for an executable named `mvn`
  (not `mvn.cmd`), and the desktop notification is bell-only. Linux is expected to
  work but has been exercised far less than macOS.
- Stuck-test warnings are not printed in `--ah-verbose`.

## Development

```
cargo test
cargo clippy --all-targets -- -D warnings
```

`src/parser.rs` is a pure `line -> events` state machine tested against real
Maven 3.9.11 logs in `tests/fixtures/`; the progress maths (`src/progress.rs`),
comparison, error rendering and hint table are pure and unit-tested too.

Licensed under the MIT license (see `LICENSE`).
