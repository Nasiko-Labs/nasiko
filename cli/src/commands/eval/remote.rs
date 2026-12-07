//! `nasiko eval …`: replay evals the cluster runs, over `/api/evals/*`, the same API the Evals
//! section of the UI uses. An eval is built from your Claude Code sessions (the cluster links each
//! to its commit through your connected GitHub account, then builds and checks a task from it), and
//! runs replay its tasks on your models.

use std::time::Duration;

use anyhow::{Result, bail};
use nasiko_utils::display::trunc;
use serde_json::{Value, json};
use tabled::settings::{Alignment, Style};
use tabled::{Table, Tabled};

use crate::api::Client;

/// How often `--wait` asks again.
const POLL: Duration = Duration::from_secs(5);
/// Sessions `nasiko eval new --limit` picks from.
const SESSIONS_READ: usize = 100;

fn client() -> Result<Client> {
    Client::from_active_cluster()
}

/// The `data` of a `{data}` answer.
fn data(mut reply: Value) -> Value {
    reply.get_mut("data").map(Value::take).unwrap_or(reply)
}

fn get(path: &str) -> Result<Value> {
    Ok(data(client()?.get_json(path)?))
}

fn post(path: &str, body: &Value) -> Result<Value> {
    Ok(data(client()?.post_json::<Value, _>(path, body)?))
}

fn print_table<T: Tabled>(rows: Vec<T>) {
    println!(
        "{}",
        Table::new(rows)
            .with(Style::blank())
            .with(Alignment::left())
    );
}

fn text(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn money(v: &Value) -> String {
    v.as_f64()
        .map(|c| format!("${c:.2}"))
        .unwrap_or_else(|| "-".into())
}

fn list(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn eval_path(id: &str) -> String {
    format!("/evals/{}", encode(id))
}

/// `nasiko eval sessions`.
pub fn sessions(limit: usize, json_out: bool) -> Result<()> {
    let all = list(&get("/evals/sessions")?["sessions"]);
    let shown: Vec<Value> = all.into_iter().take(limit).collect();
    if json_out {
        println!("{}", serde_json::to_string_pretty(&shown)?);
        return Ok(());
    }
    #[derive(Tabled)]
    struct Row {
        #[tabled(rename = "SESSION")]
        id: String,
        #[tabled(rename = "STARTED")]
        started: String,
        #[tabled(rename = "COST")]
        cost: String,
        #[tabled(rename = "REPO")]
        repo: String,
        #[tabled(rename = "TASK?")]
        label: String,
        #[tabled(rename = "STATUS")]
        status: String,
        #[tabled(rename = "TITLE")]
        title: String,
    }
    print_table(
        shown
            .iter()
            .map(|s| Row {
                id: text(&s["id"]),
                started: text(&s["started_at"]),
                cost: money(&s["cost"]),
                repo: text(&s["repo"]),
                label: text(&s["label"]),
                status: match s["eval_name"].as_str() {
                    Some(name) => format!("in {name}"),
                    None => text(&s["status"]),
                },
                title: trunc(&text(&s["title"]), 50),
            })
            .collect(),
    );
    Ok(())
}

/// What `nasiko eval new` asks for.
pub struct NewEval {
    pub sessions: Vec<String>,
    pub limit: usize,
    pub name: Option<String>,
    pub rewriter: Option<String>,
    pub reviewers: Vec<String>,
    pub gate_runs: Option<i32>,
    pub wait: bool,
}

/// `nasiko eval new`.
pub fn create(args: &NewEval) -> Result<()> {
    let session_ids = if args.sessions.is_empty() {
        let ready: Vec<String> = list(&get("/evals/sessions")?["sessions"])
            .iter()
            .take(SESSIONS_READ)
            .filter(|s| s["label"] == "ready" && s["status"] == "not_tried")
            .take(args.limit)
            .map(|s| text(&s["id"]))
            .collect();
        if ready.is_empty() {
            bail!("no session is ready to become a task: see `nasiko eval sessions`");
        }
        ready
    } else {
        args.sessions.clone()
    };
    let mut body = json!({ "session_ids": session_ids });
    if let Some(name) = &args.name {
        body["name"] = json!(name);
    }
    if let Some(r) = &args.rewriter {
        body["rewriter"] = json!(r);
    }
    if !args.reviewers.is_empty() {
        body["reviewers"] = json!(args.reviewers);
    }
    if let Some(g) = args.gate_runs {
        body["gate_runs"] = json!(g);
    }
    let id = text(&post("/evals", &body)?["id"]);
    nasiko_utils::term::print_success(&format!(
        "Eval {id} is being built from {} sessions",
        session_ids.len()
    ));
    if !args.wait {
        println!("Follow it with `nasiko eval show {id}`.");
        return Ok(());
    }
    let done = wait_until(&eval_path(&id), |e| {
        let line = format!(
            "building: {}/{} done, about {} min left",
            text(&e["build"]["done"]),
            text(&e["build"]["total"]),
            text(&e["build"]["minutes_left"])
        );
        (e["status"] != "building", line)
    })?;
    print_eval(&done);
    Ok(())
}

/// Polls `path` until `done` says so, showing its line meanwhile; returns the last answer.
fn wait_until(path: &str, done: impl Fn(&Value) -> (bool, String)) -> Result<Value> {
    loop {
        let value = get(path)?;
        let (finished, line) = done(&value);
        if finished {
            return Ok(value);
        }
        let status = nasiko_utils::term::start_status(line);
        std::thread::sleep(POLL);
        drop(status);
    }
}

/// `nasiko eval ls`.
pub fn list_evals() -> Result<()> {
    #[derive(Tabled)]
    struct Row {
        #[tabled(rename = "ID")]
        id: String,
        #[tabled(rename = "NAME")]
        name: String,
        #[tabled(rename = "STATUS")]
        status: String,
        #[tabled(rename = "TASKS")]
        tasks: String,
        #[tabled(rename = "MODELS")]
        models: String,
        #[tabled(rename = "CREATED")]
        created: String,
    }
    let evals = list(&get("/evals")?["evals"]);
    if evals.is_empty() {
        println!("No evals yet. Start one with `nasiko eval new`.");
        return Ok(());
    }
    print_table(
        evals
            .iter()
            .map(|e| Row {
                id: text(&e["id"]),
                name: trunc(&text(&e["name"]), 40),
                status: text(&e["status"]),
                tasks: text(&e["tasks"]),
                models: model_names(&e["models"]).join(", "),
                created: text(&e["created_at"]),
            })
            .collect(),
    );
    Ok(())
}

fn model_names(models: &Value) -> Vec<String> {
    list(models).iter().map(|m| text(&m["name"])).collect()
}

/// `nasiko eval show`.
pub fn show(id: &str, json_out: bool) -> Result<()> {
    let eval = get(&eval_path(id))?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&eval)?);
    } else {
        print_eval(&eval);
    }
    Ok(())
}

fn print_eval(e: &Value) {
    println!(
        "Eval {} \"{}\" ({}): {}",
        text(&e["id"]),
        text(&e["name"]),
        text(&e["repo"]),
        text(&e["status"])
    );
    if let Some(error) = e["error"].as_str() {
        println!("error: {error}");
    }
    let f = &e["funnel"];
    println!(
        "{} sessions → {} gave a task → {} ready to run",
        text(&f["sessions"]),
        text(&f["became"]),
        text(&f["ready"])
    );
    #[derive(Tabled)]
    struct Row {
        #[tabled(rename = "TASK")]
        task: String,
        #[tabled(rename = "STAGE")]
        stage: String,
        #[tabled(rename = "STATE")]
        state: String,
        #[tabled(rename = "TITLE")]
        title: String,
    }
    print_table(
        list(&e["build_rows"])
            .iter()
            .map(|r| Row {
                task: r["task_id"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("(session {})", trunc(&text(&r["session_id"]), 8))),
                stage: format!("{}/5", text(&r["stage"])),
                state: match r["reason"].as_str() {
                    Some(reason) => format!("{} ({reason})", text(&r["state"])),
                    None => text(&r["state"]),
                },
                title: trunc(
                    &r["task_title"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| text(&r["session_title"])),
                    50,
                ),
            })
            .collect(),
    );
    for run in list(&e["runs"]) {
        println!(
            "run {} ({}, {}/{} attempts): {}",
            text(&run["id"]),
            text(&run["status"]),
            text(&run["progress"]["done"]),
            text(&run["progress"]["total"]),
            list(&run["models"])
                .iter()
                .map(|m| format!("{} solved {}", text(&m["name"]), text(&m["solved"])))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

/// `nasiko eval run`.
pub fn run(id: &str, tasks: &[String], models: &[String], attempts: i32, wait: bool) -> Result<()> {
    let task_ids: Vec<String> = if tasks.is_empty() {
        list(&get(&eval_path(id))?["tasks_list"])
            .iter()
            .filter(|t| t["usable"] == true)
            .map(|t| text(&t["id"]))
            .collect()
    } else {
        tasks.to_vec()
    };
    if task_ids.is_empty() {
        bail!("the eval has no task ready to run yet: see `nasiko eval show {id}`");
    }
    let eval = post(
        &format!("{}/runs", eval_path(id)),
        &json!({"task_ids": task_ids, "models": models, "attempts": attempts}),
    )?;
    let run = &eval["runs"][0];
    let run_id = text(&run["id"]);
    nasiko_utils::term::print_success(&format!(
        "Run {run_id}: {} attempts queued",
        text(&run["progress"]["total"])
    ));
    if !wait {
        println!("Follow it with `nasiko eval show {id}`; read it with `nasiko eval report {id}`.");
        return Ok(());
    }
    wait_until(&eval_path(id), |e| {
        let r = list(&e["runs"])
            .into_iter()
            .find(|r| r["id"] == run["id"])
            .unwrap_or_default();
        let line = format!(
            "running: {}/{} attempts ended",
            text(&r["progress"]["done"]),
            text(&r["progress"]["total"])
        );
        (r["status"] != "running", line)
    })?;
    report(id, Some(&run_id), "text")
}

/// `nasiko eval report`: the newest run's, or `run`'s.
pub fn report(id: &str, run: Option<&str>, format: &str) -> Result<()> {
    let eval = get(&eval_path(id))?;
    let runs = list(&eval["runs"]);
    let Some(chosen) = (match run {
        Some(r) => runs.iter().find(|x| x["id"] == r),
        None => runs.first(),
    }) else {
        bail!("eval {id} has no such run: start one with `nasiko eval run {id} --model <name>`");
    };
    let Some(report) = chosen.get("report").filter(|r| !r.is_null()) else {
        bail!(
            "run {} has no report yet ({}): wait for it to end",
            text(&chosen["id"]),
            text(&chosen["status"])
        );
    };
    match format {
        "json" => println!("{}", serde_json::to_string_pretty(report)?),
        "text" | "md" | "markdown" => print!("{}", render(report, format != "text")),
        other => bail!("unknown format {other:?}: use text, json or md"),
    }
    Ok(())
}

/// `nasiko eval task`: the request, then each model's attempt and what it did.
pub fn task(id: &str, task: &str, run: Option<&str>, json_out: bool) -> Result<()> {
    let mut path = format!("{}/tasks/{}", eval_path(id), encode(task));
    if let Some(run) = run {
        path.push_str(&format!("?run={}", encode(run)));
    }
    let t = get(&path)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&t)?);
        return Ok(());
    }
    println!("{} ({})\n", text(&t["title"]), text(&t["difficulty"]));
    println!("{}\n", text(&t["request"]));
    for a in list(&t["attempts"]) {
        let verdict = if a["solved"] == true {
            "solved".to_string()
        } else {
            format!("not solved ({})", text(&a["outcome"]))
        };
        println!(
            "{}: {verdict}; new tests {}/{}, existing {}/{}; {} in {}",
            text(&a["model"]),
            text(&a["new_tests"]["passed"]),
            text(&a["new_tests"]["total"]),
            text(&a["existing"]["passed"]),
            text(&a["existing"]["total"]),
            money(&a["cost"]),
            text(&a["time"])
        );
        for step in list(&a["steps"]).iter().skip(1) {
            let depth = step["depth"].as_u64().unwrap_or(1) as usize;
            let extra: Vec<String> = [&step["time"], &step["tokens"]]
                .into_iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            println!(
                "{}{}{}",
                "  ".repeat(depth),
                text(&step["text"]),
                if extra.is_empty() {
                    String::new()
                } else {
                    format!("  ({})", extra.join(", "))
                }
            );
        }
        println!();
    }
    Ok(())
}

/// `nasiko eval rename`.
pub fn rename(id: &str, name: &str) -> Result<()> {
    let eval = data(client()?.patch_json::<Value, _>(&eval_path(id), &json!({ "name": name }))?);
    nasiko_utils::term::print_success(&format!("Renamed to \"{}\"", text(&eval["name"])));
    Ok(())
}

/// `nasiko eval retry`: a task (or a session that gave none) that failed for a reason that may
/// pass.
pub fn retry(id: &str, task: &str) -> Result<()> {
    post(
        &format!("{}/tasks/{}/retry", eval_path(id), encode(task)),
        &json!({}),
    )?;
    nasiko_utils::term::print_success(&format!("Building {task} again"));
    Ok(())
}

/// `nasiko eval review`.
pub fn review(
    id: &str,
    task: &str,
    clarity: u8,
    validity: u8,
    effort: &str,
    problems: Vec<String>,
) -> Result<()> {
    let eval = post(
        &format!("{}/tasks/{}/review", eval_path(id), encode(task)),
        &json!({"clarity": clarity, "test_validity": validity, "effort": effort, "other_problems": problems}),
    )?;
    let usable = list(&eval["tasks_list"])
        .iter()
        .find(|t| t["id"] == task)
        .is_some_and(|t| t["usable"] == true);
    println!(
        "Task {task}: {}",
        if usable { "ready to run" } else { "not used" }
    );
    Ok(())
}

/// `nasiko eval cancel`: stop a run; no new attempt starts.
pub fn cancel(id: &str, run: &str) -> Result<()> {
    post(
        &format!("{}/runs/{}/cancel", eval_path(id), encode(run)),
        &json!({}),
    )?;
    nasiko_utils::term::print_success(&format!("Cancelled run {run}"));
    Ok(())
}

/// `nasiko eval rm`.
pub fn delete(id: &str) -> Result<()> {
    client()?.delete(&eval_path(id))?;
    nasiko_utils::term::print_success(&format!("Deleted eval {id}"));
    Ok(())
}

/// The report's summary as a table, then each model's headline.
fn render(report: &Value, markdown: bool) -> String {
    let pct = |v: &Value| {
        v.as_f64()
            .map(|x| format!("{:.0}%", x * 100.0))
            .unwrap_or_else(|| "-".into())
    };
    let rate = |r: &Value| {
        if r.is_null() {
            return "-".to_string();
        }
        format!(
            "{} ({}–{})",
            pct(&r["value"]),
            pct(&r["low95"]),
            pct(&r["high95"])
        )
    };
    let mut rows = vec![[
        "model".to_string(),
        "resolved".into(),
        "matched control".into(),
        "cost".into(),
        "saving vs original".into(),
        "saving vs control".into(),
        "attempts".into(),
    ]];
    for m in list(&report["summary"]) {
        let control = if m["is_control"] == true {
            " (control)"
        } else {
            ""
        };
        rows.push([
            format!("{}{control}", text(&m["model"])),
            rate(&m["resolved"]),
            rate(&m["match_rate"]),
            money(&m["cost_usd"]),
            pct(&m["saving_vs_original"]),
            pct(&m["saving_vs_control"]),
            text(&m["attempts"]),
        ]);
    }
    let mut out = String::new();
    for (i, row) in rows.iter().enumerate() {
        if markdown {
            out.push_str(&format!("| {} |\n", row.join(" | ")));
            if i == 0 {
                out.push_str(&format!("|{}\n", "---|".repeat(row.len())));
            }
        } else {
            out.push_str(&format!(
                "{:<28} {:<20} {:<20} {:<10} {:<19} {:<18} {}\n",
                row[0], row[1], row[2], row[3], row[4], row[5], row[6]
            ));
        }
    }
    out.push('\n');
    if let Some(headlines) = report["headlines"].as_object() {
        for line in headlines.values().filter_map(Value::as_str) {
            out.push_str(&format!("{}{line}\n", if markdown { "- " } else { "" }));
        }
    }
    out
}

/// A value for a URL path or query: ids are plain, but never trust input.
fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_render_a_row_per_model_and_the_headlines() {
        let report = json!({
            "summary": [{
                "model": "haiku", "is_control": false, "attempts": 4,
                "resolved": {"value": 0.5, "low95": 0.25, "high95": 0.75, "n": 4},
                "match_rate": null, "cost_usd": 0.12, "saving_vs_original": 0.4,
                "saving_vs_control": null
            }],
            "headlines": {"haiku": "haiku matched the original sessions on 50% of tasks."}
        });
        let md = render(&report, true);
        assert!(
            md.contains("| haiku | 50% (25%–75%) | - | $0.12 | 40% | - | 4 |"),
            "{md}"
        );
        assert!(md.contains("- haiku matched"));
        assert!(render(&report, false).contains("haiku"));
    }

    #[test]
    fn path_values_are_encoded() {
        assert_eq!(encode("a b/c"), "a%20b%2Fc");
        assert_eq!(eval_path("e:1"), "/evals/e%3A1");
        assert_eq!(data(json!({"data": [1]})), json!([1]));
        assert_eq!(data(json!([1])), json!([1]));
    }
}
