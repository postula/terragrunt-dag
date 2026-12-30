//! Exercise the report command through its public stdin/stdout contract.

use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Output, Stdio};

fn run(args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_terragrunt-dag"))
        .arg("report")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn report(args: &[&str], input: &str) -> Value {
    let out = run(args, input);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn pages(report: &Value) -> Vec<&str> {
    let pages: Vec<_> = report["pages"].as_array().unwrap().iter().map(|p| p.as_str().unwrap()).collect();
    assert!(pages[0].starts_with(report["summary"].as_str().unwrap()));
    assert!(pages.iter().all(|page| !page.is_empty() && page.len() + 1024 <= 60_000));
    pages
}

#[test]
fn risk_order_totals_and_incomplete_selection() {
    let root = tempfile::tempdir().unwrap();
    for dir in ["team", "team/dev", "team/test"] {
        std::fs::create_dir(root.path().join(dir)).unwrap();
        std::fs::write(root.path().join(dir).join("env.hcl"), "").unwrap();
    }
    let input = json!({"units":[
        {"unit":"team/dev/api","status":"changed","create":2,"update":1,"text":"update"},
        {"unit":"team/test/web","status":"changed","create":1,"destroy":1,"text":"replace"},
        {"unit":"team/dev/db","status":"failed","text":"access denied"},
        {"unit":"base/outputs","status":"changed","environment":"common|shared"},
        {"unit":"team/clean","status":"unchanged","text":"discard this"}
    ], "instructions":"DO NOT SHOW"});
    let result = report(&[root.path().to_str().unwrap(), "--expected", "6"], &input.to_string());
    assert_eq!(result["ok"], false);
    let page = pages(&result)[0];
    assert!(page.contains("3 changed · 1 unchanged · 1 failed"));
    assert!(page.contains("Expected 6 units, received 5"));
    assert!(page.contains("| team/dev | 1 | 2 | 1 | 0 |"));
    assert!(page.contains("| common&#124;shared | 1 | 0 | 0 | 0 |"));
    assert!(page.contains("| **Total** | 3 | 3 | 1 | 1 |"));
    assert!(page.find("dev/db").unwrap() < page.find("test/web").unwrap());
    assert!(page.find("test/web").unwrap() < page.find("dev/api").unwrap());
    assert!(page.contains("outputs or moves only"));
    assert!(page.contains("Unchanged units (1)"));
    assert!(!page.contains("discard this"));
    assert!(!page.contains("DO NOT SHOW"));
}

#[test]
fn empty_and_missing_results_are_distinct() {
    let empty = r#"{"units":[]}"#;
    let none = report(&["--expected", "0"], empty);
    assert_eq!(none["ok"], true);
    assert!(pages(&none)[0].contains("No eligible units"));
    let missing = report(&["--expected", "1"], empty);
    assert_eq!(missing["ok"], false);
    assert!(pages(&missing)[0].contains("Incomplete"));
}

#[test]
fn replan_returns_fewer_pages_without_repeating_operator_instructions() {
    let mut units: Vec<_> = (0..35)
        .map(|i| {
            json!({
                "unit":format!("service-{i:02}"), "status":"changed", "create":1,
                "text":format!("{}\nend-{i:02}", "é".repeat(2000))
            })
        })
        .collect();
    let render = |units: &[Value]| {
        report(
            &["--expected", &units.len().to_string()],
            &json!({"units":units,"instructions":"Reviewed operation only"}).to_string(),
        )
    };
    let first = render(&units);
    assert_eq!(first["ok"], true);
    let parts = pages(&first);
    assert_eq!(parts.len(), 3);
    assert!(first["summary"].as_str().unwrap().contains("Reviewed operation only"));
    assert!(parts[1..].iter().all(|p| !p.contains("Reviewed operation only")));
    for i in 0..35 {
        let start = format!("service-{i:02}");
        let end = format!("end-{i:02}");
        assert_eq!(parts.iter().filter(|p| p.contains(&start) && p.contains(&end)).count(), 1);
    }
    units.reverse();
    assert_eq!(render(&units), first);
    let next = render(&units[..1]);
    assert_eq!(pages(&next).len(), 1);
    assert!(!pages(&next)[0].contains("service-00"));
}

#[test]
fn unchanged_tree_is_collapsed_without_losing_names() {
    let names: Vec<_> = (0..800).map(|i| format!("unit-{i:04}/{}", "x".repeat(100))).collect();
    let units: Vec<_> = names.iter().map(|name| json!({"unit":name,"status":"unchanged"})).collect();
    let result = report(&["--expected", "800"], &json!({"units":units}).to_string());
    let parts = pages(&result);
    assert!(parts.len() > 1);
    for part in &parts {
        assert!(part.contains("<details><summary>Unchanged units (800)"));
        assert!(part.ends_with("</details>"));
    }
    let all = parts.join("");
    for name in names {
        assert_eq!(all.matches(&name).count(), 1);
    }
}

#[test]
fn unicode_lines_and_hostile_delimiters_round_trip_with_complete_fences() {
    let text = format!("start\n~~~\n```\n</details>\n{}\n{}\nend", "🧪".repeat(35_000), "`````~~~~~".repeat(200));
    let input = json!({"units":[{"unit":"svc/<img>@user","status":"changed","text":text}]});
    let result = report(&["--expected", "1", "--max-bytes", "2000", "--reserve-bytes", "231"], &input.to_string());
    let parts = pages(&result);
    assert!(parts.len() > 3);
    let mut recovered = String::new();
    for part in parts {
        assert!(part.len() + 231 <= 2000);
        let Some((_, section)) = part.split_once("<details><summary>") else {
            continue;
        };
        let (heading, code) = section.split_once("</summary>\n\n").unwrap();
        assert!(heading.contains("svc/&#60;img&#62;&#64;user"));
        assert_eq!(heading.contains("(continued)"), !recovered.is_empty());
        let (fence, rest) = code.split_once('\n').unwrap();
        assert!(fence.len() >= 3);
        let fragment = rest.strip_suffix(&format!("\n{fence}\n\n</details>")).unwrap();
        assert!(!fragment.contains(fence));
        recovered.push_str(fragment);
    }
    assert_eq!(recovered, text);
}

#[test]
fn journal_reports_last_outcomes_without_counting_starts_twice() {
    let data = r#"{"index":0,"unit":"cache","status":"running"}
{"index":0,"unit":"cache","status":"applied"}
{"index":1,"unit":"database","status":"running"}
{"index":1,"unit":"database","status":"failed"}
{"index":2,"unit":"app","status":"blocked"}
{"index":3,"unit":"worker","status":"launch_failed"}
{"index":4,"unit":"queue","status":"expired"}
{"index":5,"unit":"storage","status":"running"}"#;
    let result = report(&["--journal", "--expected", "7"], data);
    assert_eq!(result["ok"], false);
    let page = pages(&result)[0];
    assert!(page.contains("6 units reported · 1 applied · 2 failed · 1 interrupted · 1 blocked · 1 expired"));
    assert!(page.contains("outcome unknown"));
    assert!(page.contains("Expected 7 units, received 6"));
    assert!(page.find("database").unwrap() < page.find("cache").unwrap());
    assert_eq!(
        report(&["--journal", "--expected", "1"], &data.lines().take(2).collect::<Vec<_>>().join("\n"))["ok"],
        true
    );
    assert_eq!(report(&["--journal", "--expected", "1"], "")["ok"], false);
}

#[test]
fn environment_table_repeats_headers_when_rows_need_multiple_pages() {
    let units: Vec<_> = (0..40)
        .map(|i| {
            json!({
                "unit":format!("service-{i}"), "environment":format!("group-{i:02}"), "status":"changed","update":1
            })
        })
        .collect();
    let result = report(
        &["--expected", "40", "--max-bytes", "500", "--reserve-bytes", "100"],
        &json!({"units":units}).to_string(),
    );
    let parts = pages(&result);
    assert!(parts.iter().filter(|p| p.contains("| Environment |")).count() > 1);
    for page in &parts {
        assert!(page.len() <= 400);
        if page.contains("group-") {
            assert!(page.contains("| Environment |"));
        }
    }
    assert_eq!(parts.join("").matches("| group-").count(), 40);
    assert!(parts.join("").contains("| **Total** | 40 | 0 | 40 | 0 |"));
}

#[test]
fn unsafe_inputs_and_unrenderable_budgets_fail_without_echoing_content() {
    for input in [
        json!({"units":[{"unit":"../outside","status":"changed"}]}),
        json!({"units":[{"unit":"a","status":"failed"},{"unit":"a","status":"changed"}]}),
        json!({"units":[{"unit":"a","status":"unchanged","destroy":1}]}),
        json!({"units":[{"unit":"a","status":"changed","state":"private"}]}),
        json!({"units":[{"unit":"a","status":"changed"}],"instructions":"private".repeat(1000)}),
    ] {
        let result = run(&["--expected", "1", "--max-bytes", "1600"], &input.to_string());
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&result.stderr).contains("private"));
    }
    for input in [r#"{"unit":"api","index":0,"status":"failed","log":"private"}"#, "private"] {
        let result = run(&["--journal", "--expected", "1"], input);
        assert!(!result.status.success());
        assert!(!String::from_utf8_lossy(&result.stderr).contains("private"));
    }
}

#[test]
fn exact_selection_catches_a_wrong_unit_with_the_right_count() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("matrix.json");
    let args = ["--expected-from", path.to_str().unwrap()];
    let matrix = json!({"include": [
        {"working-directory": "a", "skip": false},
        {"units": [{"working-directory": "b"}]},
    ]});
    std::fs::write(&path, matrix.to_string()).unwrap();
    let rows = |second: &str, status: &str| {
        let first = json!({"units": [{"unit": "a", "status": "unchanged"}]});
        let second = json!({"units": [{"unit": second, "status": status}]});
        format!("{first}\n{second}")
    };

    let exact = report(&args, &rows("b", "skipped"));
    assert_eq!(exact["ok"], true);
    assert_eq!(exact["units"].as_array().unwrap().len(), 2);

    let failed = report(&args, &rows("b", "failed"));
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["units"][0]["status"], "failed"); // risk order

    let wrong = report(&args, &rows("c", "unchanged"));
    assert_eq!((&wrong["ok"], &wrong["units"]), (&json!(false), &Value::Null));
    let page = pages(&wrong)[0];
    assert!(page.contains("<code>b</code> · missing") && page.contains("<code>c</code> · not selected"));

    std::fs::write(&path, json!({"include": [{"working-directory": "", "skip": true}]}).to_string()).unwrap();
    let empty = report(&args, "");
    assert_eq!((&empty["ok"], &empty["units"]), (&json!(true), &json!([])));

    assert!(!run(&[], "").status.success());
    assert!(!run(&["--expected-from", "nowhere.json"], "").status.success());
}

#[test]
fn imports_and_forgotten_resources_are_visible() {
    let input = json!({"units": [
        {"unit": "a", "status": "changed", "import": 2},
        {"unit": "b", "status": "changed", "forget": 1},
    ]});
    let report = report(&["--expected", "2"], &input.to_string());
    let page = pages(&report)[0];
    assert!(page.contains("| Other | 2 | 0 | 0 | 0 | 2 | 1 |"));
    assert!(page.contains("+0 ~0 -0 · 2 import"));
    assert!(page.contains("+0 ~0 -0 · 1 forget"));
    assert!(!run(&["--expected", "1"], r#"{"units":[{"unit":"a","status":"skipped","import":1}]}"#).status.success());
}
