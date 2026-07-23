//! Post-run recovery of test failures from Surefire/Failsafe XML reports.
//!
//! Maven's stdout is not always a complete record of what failed: a forked-VM
//! crash, parallel forks interleaving output, `-q`, redirected test output
//! (`<redirectTestOutputToFile>`), `-Dmaven.test.failure.ignore=true`, or a
//! truncated log can all hide per-test detail that
//! `target/surefire-reports/TEST-*.xml` still carries authoritatively.
//!
//! This module runs **after** the stdout filter and compares the XML-reported
//! failures against the filtered text. Failures already present in the text
//! are left alone; only the ones stdout missed are appended, in
//! `[ERROR]`-prefixed native style. When stdout already tells the whole story
//! — the overwhelmingly common case — the filtered output is returned
//! unchanged, byte for byte. Reports older than the run's start time are
//! ignored (`parse_dir` mtime gate), so stale files from a previous run can
//! never leak in.

use crate::cmds::jvm::surefire_reports::{self, FailureKind, SurefireResult, TestFailure};
use crate::core::truncate::CAP_WARNINGS;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Cap on appended recovered-failure blocks — same test-failure cap class as
/// `MAX_MVN_FAILING_CLASSES` in `mvn_cmd.rs`.
const MAX_RECOVERED_FAILURES: usize = CAP_WARNINGS;

/// Report directories for the working dir plus depth-1 reactor modules
/// (`cwd/<module>/target/{surefire,failsafe}-reports`).
fn discover_report_dirs(cwd: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut surefire: Vec<PathBuf> = Vec::new();
    let mut failsafe: Vec<PathBuf> = Vec::new();

    let mut probe_target = |target: PathBuf| {
        let sf = target.join("surefire-reports");
        if sf.is_dir() {
            surefire.push(sf);
        }
        let fs = target.join("failsafe-reports");
        if fs.is_dir() {
            failsafe.push(fs);
        }
    };

    // Single-module / direct: cwd/target/...
    probe_target(cwd.join("target"));

    // Reactor modules: cwd/<module>/target/...
    let Ok(entries) = std::fs::read_dir(cwd) else {
        return (surefire, failsafe);
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Skip dot-dirs, the cwd-level target itself (already probed),
        // and well-known non-module dirs to keep the walk cheap.
        if name.starts_with('.')
            || name == "target"
            || name == "src"
            || name == "node_modules"
            || name == "build"
            || name == "out"
        {
            continue;
        }
        probe_target(path.join("target"));
    }

    (surefire, failsafe)
}

/// Parse every report dir and merge into one result. `None` when no dir
/// produced any parsed reports.
fn collect(
    dirs: &[PathBuf],
    since: SystemTime,
    app_packages: &[String],
) -> Option<SurefireResult> {
    let mut merged: Option<SurefireResult> = None;
    for dir in dirs {
        let Some(r) = surefire_reports::parse_dir(dir, Some(since), app_packages) else {
            continue;
        };
        match &mut merged {
            Some(acc) => {
                acc.summary.add(&r.summary);
                acc.failures.extend(r.failures);
                acc.files_read += r.files_read;
                acc.files_skipped_stale += r.files_skipped_stale;
                acc.files_malformed += r.files_malformed;
            }
            None => merged = Some(r),
        }
    }
    merged
}

/// A failure counts as "already in the text" when the text mentions its
/// `Class.method` — either fully qualified (per-test sublines:
/// `[ERROR] com.example.FooTest.bar -- Time elapsed …`) or short-class
/// (failures-summary entries: `[ERROR]   FooTest.bar:42 …`).
fn text_mentions(filtered: &str, f: &TestFailure) -> bool {
    if f.test_class.is_empty() || f.test_method.is_empty() {
        // Malformed report entry — never treat it as missing.
        return true;
    }
    let fqn = format!("{}.{}", f.test_class, f.test_method);
    if filtered.contains(&fqn) {
        return true;
    }
    let short = f.test_class.rsplit('.').next().unwrap_or(&f.test_class);
    filtered.contains(&format!("{}.{}", short, f.test_method))
}

fn push_prefixed(out: &mut String, indent: &str, text: &str) {
    for line in text.lines() {
        out.push_str("[ERROR] ");
        out.push_str(indent);
        out.push_str(line);
        out.push('\n');
    }
}

fn render_recovered(missing: &[&TestFailure], source_label: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "[ERROR] {} test failure(s) found in {} XML reports but missing from build output:\n",
        missing.len(),
        source_label
    ));
    for f in missing.iter().take(MAX_RECOVERED_FAILURES) {
        let marker = match f.kind {
            FailureKind::Failure => "<<< FAILURE!",
            FailureKind::Error => "<<< ERROR!",
        };
        out.push_str(&format!(
            "[ERROR]   {}.{} {}\n",
            f.test_class, f.test_method, marker
        ));
        let header = match (&f.failure_type, &f.message) {
            (Some(t), Some(m)) => Some(format!("{}: {}", t, m)),
            (Some(t), None) => Some(t.clone()),
            (None, Some(m)) => Some(m.clone()),
            (None, None) => None,
        };
        if let Some(h) = header {
            // The stack trace usually opens with the same `Type: message`
            // line — don't print it twice.
            let duplicated = f
                .stack_trace
                .as_deref()
                .is_some_and(|st| st.lines().next() == Some(h.as_str()));
            if !duplicated {
                push_prefixed(&mut out, "    ", &h);
            }
        }
        if let Some(st) = &f.stack_trace {
            push_prefixed(&mut out, "    ", st);
        }
        if let Some(o) = &f.test_output {
            out.push_str("[ERROR]     --- captured test output ---\n");
            push_prefixed(&mut out, "    ", o);
        }
    }
    if missing.len() > MAX_RECOVERED_FAILURES {
        out.push_str(&format!(
            "… +{} more recovered failures\n",
            missing.len() - MAX_RECOVERED_FAILURES
        ));
    }
    out
}

/// Compare fresh XML reports against the filtered stdout and append the
/// failures stdout missed. Returns the input unchanged when there is nothing
/// to add (no reports, no failures, or every failure already visible).
pub(crate) fn recover_missing_failures(
    filtered: &str,
    cwd: &Path,
    since: SystemTime,
    app_packages: &[String],
) -> String {
    let (sf_dirs, fs_dirs) = discover_report_dirs(cwd);
    let sf = collect(&sf_dirs, since, app_packages);
    let fs = collect(&fs_dirs, since, app_packages);

    let missing_sf: Vec<&TestFailure> = sf
        .iter()
        .flat_map(|r| r.failures.iter())
        .filter(|f| !text_mentions(filtered, f))
        .collect();
    let missing_fs: Vec<&TestFailure> = fs
        .iter()
        .flat_map(|r| r.failures.iter())
        .filter(|f| !text_mentions(filtered, f))
        .collect();

    if missing_sf.is_empty() && missing_fs.is_empty() {
        return filtered.to_string();
    }

    let source_label = match (missing_sf.is_empty(), missing_fs.is_empty()) {
        (false, true) => "surefire",
        (true, false) => "failsafe",
        _ => "surefire+failsafe",
    };
    let mut missing = missing_sf;
    missing.extend(missing_fs);

    let mut out = String::from(filtered.trim_end_matches('\n'));
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(&render_recovered(&missing, source_label));

    // Blind-stdout case (`-q`, forked-VM crash, truncation): no aggregate
    // `Tests run:` line survived filtering — restore it from the XML so the
    // headline counts are visible again.
    if !filtered.contains("Tests run:") {
        let s = sf.as_ref().map(|r| &r.summary);
        let f = fs.as_ref().map(|r| &r.summary);
        let (mut run, mut fail, mut err, mut skip) = (0, 0, 0, 0);
        for sum in [s, f].into_iter().flatten() {
            run += sum.run;
            fail += sum.failures;
            err += sum.errors;
            skip += sum.skipped;
        }
        out.push_str(&format!(
            "[ERROR] Tests run: {}, Failures: {}, Errors: {}, Skipped: {} (from XML reports)\n",
            run, fail, err, skip
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fabricate a project dir with a fresh copy of a surefire fixture.
    fn project_with_reports(fixtures: &[&str]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("target/surefire-reports");
        std::fs::create_dir_all(&dir).unwrap();
        for name in fixtures {
            let src = std::path::Path::new("tests/fixtures/java/surefire-reports").join(name);
            std::fs::copy(&src, dir.join(name)).expect("copy fixture");
        }
        tmp
    }

    fn epoch() -> SystemTime {
        SystemTime::UNIX_EPOCH
    }

    #[test]
    fn unchanged_when_no_reports_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let text = "[INFO] BUILD FAILURE\n";
        assert_eq!(
            recover_missing_failures(text, tmp.path(), epoch(), &[]),
            text
        );
    }

    #[test]
    fn unchanged_when_stdout_already_covers_failures() {
        let tmp = project_with_reports(&["TEST-com.example.FailingTest.xml"]);
        let text = "[ERROR] com.example.FailingTest.shouldReturnUser -- Time elapsed: 0.1 s <<< FAILURE!\n\
                    [ERROR] com.example.FailingTest.shouldHandleNull -- Time elapsed: 0.1 s <<< FAILURE!\n\
                    [ERROR] Tests run: 7, Failures: 2, Errors: 0, Skipped: 0\n\
                    [INFO] BUILD FAILURE\n";
        assert_eq!(
            recover_missing_failures(text, tmp.path(), epoch(), &[]),
            text
        );
    }

    #[test]
    fn short_class_summary_mention_counts_as_covered() {
        let tmp = project_with_reports(&["TEST-com.example.FailingTest.xml"]);
        // Failures-summary style: short class name + method, no FQN anywhere.
        let text = "[ERROR] Failures:\n\
                    [ERROR]   FailingTest.shouldReturnUser:42 expected:<200> but was:<404>\n\
                    [ERROR]   FailingTest.shouldHandleNull:55 Unexpected exception\n\
                    [ERROR] Tests run: 7, Failures: 2, Errors: 0, Skipped: 0\n\
                    [INFO] BUILD FAILURE\n";
        assert_eq!(
            recover_missing_failures(text, tmp.path(), epoch(), &[]),
            text
        );
    }

    #[test]
    fn appends_failures_missing_from_stdout() {
        let tmp = project_with_reports(&["TEST-com.example.FailingTest.xml"]);
        // Simulates a blind stdout: footer only (e.g. forked-VM crash or -q).
        let text = "[INFO] BUILD FAILURE\n";
        let out = recover_missing_failures(text, tmp.path(), epoch(), &[]);
        assert!(out.contains("found in surefire XML reports"), "{out}");
        assert!(
            out.contains("com.example.FailingTest.shouldReturnUser <<< FAILURE!"),
            "{out}"
        );
        assert!(
            out.contains("com.example.FailingTest.shouldHandleNull <<< FAILURE!"),
            "{out}"
        );
        // Assertion detail recovered from XML.
        assert!(out.contains("expected"), "{out}");
        // Aggregate restored because stdout had no `Tests run:` line.
        assert!(
            out.contains("Tests run: 4, Failures: 2, Errors: 0, Skipped: 0 (from XML reports)"),
            "{out}"
        );
        // Exception header is not duplicated (it opens the stack trace too).
        assert_eq!(
            out.matches("org.opentest4j.AssertionFailedError: expected:<200> but was:<404>")
                .count(),
            1,
            "{out}"
        );
    }

    #[test]
    fn app_packages_collapse_framework_frames() {
        let tmp = project_with_reports(&["TEST-com.example.FailingTest.xml"]);
        let out = recover_missing_failures(
            "[INFO] BUILD FAILURE\n",
            tmp.path(),
            epoch(),
            &["com.example".to_string()],
        );
        assert!(
            out.contains("at com.example.FailingTest.shouldReturnUser"),
            "app frame kept: {out}"
        );
        assert!(
            !out.contains("at org.junit."),
            "framework frames collapsed: {out}"
        );
    }

    #[test]
    fn appended_block_is_error_prefixed() {
        let tmp = project_with_reports(&["TEST-com.example.FailingTest.xml"]);
        let out = recover_missing_failures("[INFO] BUILD FAILURE\n", tmp.path(), epoch(), &[]);
        let appended = out
            .split("[INFO] BUILD FAILURE")
            .nth(1)
            .expect("appended block");
        for line in appended.lines().filter(|l| !l.trim().is_empty()) {
            assert!(
                line.starts_with("[ERROR]") || line.starts_with("…"),
                "unprefixed line leaked: {line:?}"
            );
        }
    }

    #[test]
    fn recovers_captured_output_for_failed_tests() {
        let tmp = project_with_reports(&["TEST-com.example.FailingTestWithLogs.xml"]);
        let out = recover_missing_failures("[INFO] BUILD FAILURE\n", tmp.path(), epoch(), &[]);
        assert!(out.contains("--- captured test output ---"), "{out}");
        assert!(out.contains("Connection refused"), "{out}");
    }

    #[test]
    fn partial_coverage_appends_only_missing() {
        let tmp = project_with_reports(&["TEST-com.example.FailingTest.xml"]);
        // stdout carried the first failure but lost the second (interleave).
        let text = "[ERROR] com.example.FailingTest.shouldReturnUser -- Time elapsed: 0.1 s <<< FAILURE!\n\
                    [ERROR] Tests run: 7, Failures: 2, Errors: 0, Skipped: 0\n\
                    [INFO] BUILD FAILURE\n";
        let out = recover_missing_failures(text, tmp.path(), epoch(), &[]);
        assert!(out.contains("1 test failure(s) found"), "{out}");
        assert!(
            out.contains("com.example.FailingTest.shouldHandleNull <<< FAILURE!"),
            "{out}"
        );
        // The covered one is not re-rendered in the recovery block.
        assert_eq!(out.matches("shouldReturnUser").count(), 1, "{out}");
        // Aggregate NOT duplicated — stdout already had one.
        assert!(!out.contains("(from XML reports)"), "{out}");
    }

    #[test]
    fn stale_reports_are_ignored() {
        let tmp = project_with_reports(&["TEST-com.example.FailingTest.xml"]);
        // `since` far in the future -> every report is stale.
        let future = SystemTime::now() + std::time::Duration::from_secs(3600);
        let text = "[INFO] BUILD FAILURE\n";
        assert_eq!(
            recover_missing_failures(text, tmp.path(), future, &[]),
            text
        );
    }

    #[test]
    fn discovers_reactor_module_reports() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("service-a/target/surefire-reports");
        std::fs::create_dir_all(&dir).unwrap();
        let src = std::path::Path::new(
            "tests/fixtures/java/surefire-reports/TEST-com.example.FailingTest.xml",
        );
        std::fs::copy(src, dir.join("TEST-com.example.FailingTest.xml")).unwrap();

        let out = recover_missing_failures("[INFO] BUILD FAILURE\n", tmp.path(), epoch(), &[]);
        assert!(
            out.contains("com.example.FailingTest.shouldReturnUser"),
            "module-level reports discovered: {out}"
        );
    }

    #[test]
    fn passing_run_with_reports_is_untouched() {
        let tmp = project_with_reports(&["TEST-com.example.PassingTest.xml"]);
        let text = "[INFO] BUILD SUCCESS\n";
        assert_eq!(
            recover_missing_failures(text, tmp.path(), epoch(), &[]),
            text
        );
    }

    #[test]
    fn cap_limits_rendered_blocks_and_counts_rest() {
        let failures: Vec<TestFailure> = (0..CAP_WARNINGS + 3)
            .map(|i| TestFailure {
                test_class: format!("com.example.T{i}"),
                test_method: "m".into(),
                kind: FailureKind::Failure,
                message: Some("boom".into()),
                failure_type: None,
                stack_trace: None,
                test_output: None,
            })
            .collect();
        let refs: Vec<&TestFailure> = failures.iter().collect();
        let out = render_recovered(&refs, "surefire");
        assert_eq!(out.matches("<<< FAILURE!").count(), CAP_WARNINGS);
        assert!(out.contains("… +3 more recovered failures"), "{out}");
    }
}
