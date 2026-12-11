use std::io::ErrorKind;
use std::path::Path;

use crate::context::AnalysisContext;
use crate::facts::{CodeFacts, PortUse};
use crate::rules::id;
use crate::schema::{Finding, Outcome};

/// The Dockerfile, start command, bind address and port rules. Each check is
/// independent, so every one that fires is reported; only a missing
/// Dockerfile stops the rest, since they all read it.
pub fn collect(dir: &Path, code: &CodeFacts, context: &AnalysisContext) -> Vec<Finding> {
    let mut findings = Vec::new();
    // Without a Dockerfile the bind and port checks still run on the code:
    // every problem is reported at once, not one per upload.
    let dockerfile = match std::fs::read_to_string(dir.join("Dockerfile")) {
        Ok(contents) => Some(contents),
        Err(error) => {
            findings.push(dockerfile_unusable(&error));
            None
        }
    };
    if let Some(dockerfile) = &dockerfile
        && !dockerfile
            .lines()
            .any(|l| starts_with_instruction(l, "CMD") || starts_with_instruction(l, "ENTRYPOINT"))
    {
        findings.push(Finding::in_source(
            id::NO_START_COMMAND,
            Outcome::Gap,
            "The Dockerfile has no CMD or ENTRYPOINT, so the container exits as soon as it starts.",
        ));
    }
    findings.extend(localhost_only_bind(
        dockerfile.as_deref().unwrap_or_default(),
        code,
    ));
    findings.extend(port_problem(dockerfile.as_deref(), code, context));
    findings
}

/// `validate_agent_zip` already refuses an upload without a Dockerfile, but
/// other ways in (a GitHub import, a CLI check) reach X-ray without that gate.
fn dockerfile_unusable(error: &std::io::Error) -> Finding {
    if error.kind() == ErrorKind::NotFound {
        Finding::in_source(
            id::DOCKERFILE_MISSING,
            Outcome::Gap,
            "There is no Dockerfile at the root of the agent.",
        )
    } else {
        Finding::in_source(
            id::DOCKERFILE_MISSING,
            Outcome::Unknown,
            format!("The Dockerfile could not be read: {error}."),
        )
    }
}

/// Addresses that mean "this container only": a server listening there is
/// unreachable from outside it.
const LOOPBACK_HOSTS: &[&str] = &["127.0.0.1", "localhost", "::1"];

/// Addresses that listen on every interface.
const WILDCARD_HOSTS: &[&str] = &["0.0.0.0", "::"];

/// A container that only binds to 127.0.0.1 is unreachable from outside
/// itself: it works locally and breaks on the platform.
///
/// Read from the listen addresses the reader found, never from any string
/// that mentions an address: a CORS allowlist entry `http://127.0.0.1:3000`
/// made four of the platform's own agents read as unable to run. A wildcard
/// anywhere it could apply clears it — in the code, or passed by the
/// Dockerfile's start command (`--host 0.0.0.0`), which overrides a flag's
/// `localhost` default.
fn localhost_only_bind(dockerfile: &str, code: &CodeFacts) -> Option<Finding> {
    let loopback = code
        .bind_hosts
        .iter()
        .find(|host| LOOPBACK_HOSTS.contains(&host.value.as_str()))?;
    let wildcard_in_code = code
        .bind_hosts
        .iter()
        .any(|host| WILDCARD_HOSTS.contains(&host.value.as_str()));
    if wildcard_in_code || start_command_binds_all(dockerfile) {
        return None;
    }
    Some(
        Finding::in_source(
            id::BINDS_LOCALHOST_ONLY,
            Outcome::Gap,
            format!(
                "The code listens on {} and never on 0.0.0.0.",
                loopback.value
            ),
        )
        .at(loopback.at.clone()),
    )
}

fn start_command_binds_all(dockerfile: &str) -> bool {
    dockerfile.lines().any(|line| {
        (starts_with_instruction(line, "CMD") || starts_with_instruction(line, "ENTRYPOINT"))
            && line.contains(WILDCARD_HOSTS[0])
    })
}

/// The Dockerfile mentioning the default port only proves the *image*
/// declares it; it says nothing about the port the process binds. Both
/// hardcoding shapes are read structurally, so neither depends on formatting:
///
///   uvicorn.run(app, port=5000)                    → a run call's kwarg
///   @click.option("--port", default=5000)           → a flag's default
///   parser.add_argument("--port", default=5000)     → same, argparse
///
/// With no Dockerfile (`None`), only what the code says is checked.
fn port_problem(
    dockerfile: Option<&str>,
    code: &CodeFacts,
    context: &AnalysisContext,
) -> Option<Finding> {
    let routed = context.primary_port();
    // Port 0 asks the OS for any free port: a helper listener the platform
    // never routes to, not the agent's server.
    let Some(first_use) = code.ports.iter().find(|p| !is_ephemeral(&p.value)) else {
        return dockerfile
            .filter(|d| !declares_a_routed_port(d, context))
            .map(|_| {
                Finding::in_source(
                    id::PORT_MISMATCH,
                    Outcome::Unknown,
                    format!(
                        "The Dockerfile does not mention the port the platform calls, {routed}."
                    ),
                )
            });
    };
    let finding = match &first_use.value {
        PortUse::Literal(port) => literal_port_problem(
            *port,
            format!("The code hardcodes port {port}, but the platform calls port {routed}."),
            dockerfile,
            context,
        )?,
        PortUse::Flag { name, default } => {
            match start_command_flag(dockerfile.unwrap_or_default(), name) {
                None => literal_port_problem(
                    *default,
                    format!(
                        "The code's -{name} flag defaults to port {default} and the start command \
                     does not set it, but the platform calls port {routed}."
                    ),
                    dockerfile,
                    context,
                )?,
                // `--port $PORT` in a shell: the platform sets `PORT`.
                Some(value) if value.starts_with('$') => return None,
                Some(value) => match value.parse::<i64>() {
                    Ok(port) if context.routes_to(port) => return None,
                    Ok(port) => Finding::in_source(
                        id::PORT_MISMATCH,
                        Outcome::Gap,
                        format!(
                            "The start command passes -{name} {port}, but the platform calls port {routed}."
                        ),
                    ),
                    Err(_) => Finding::in_source(
                        id::PORT_MISMATCH,
                        Outcome::Unknown,
                        format!(
                            "Could not tell which port the app listens on: the start command passes -{name} {value}."
                        ),
                    ),
                },
            }
        }
        PortUse::EnvFallback { var, default } => {
            env_port_problem(var, *default, dockerfile, context)?
        }
        // The port reaches the server through something the reader can't
        // evaluate. Reporting a pass here was a confirmed false pass, and
        // guessing a value would risk the opposite error.
        PortUse::Unresolvable(reason) => Finding::in_source(
            id::PORT_MISMATCH,
            Outcome::Unknown,
            format!("Could not tell which port the app listens on: {reason}."),
        ),
    };
    Some(finding.at(first_use.at.clone()))
}

/// The env var the platform sets to the port it calls, for every agent
/// (`oss/server/src/agents/mod.rs`).
const PLATFORM_PORT_VAR: &str = "PORT";

/// A port read from `var`, falling back to `default`: which one the agent
/// listens on depends on who sets `var`.
///
/// - `PORT`: the platform does, to the port it calls.
/// - The Dockerfile's `ENV`: that value is the port.
/// - The deploy does not: the fallback is the port. The a2a-js push
///   notification sample listens on `WEBHOOK_PORT || 42424`.
/// - The deploy does, or a local check cannot tell: X-ray cannot see the
///   value, so a fallback that is not the routed port is `Unknown`.
fn env_port_problem(
    var: &str,
    default: i64,
    dockerfile: Option<&str>,
    context: &AnalysisContext,
) -> Option<Finding> {
    let routed = context.primary_port();
    if var == PLATFORM_PORT_VAR {
        // The routed port; only the Dockerfile's own declaration is left to check.
        return literal_port_problem(i64::from(routed), String::new(), dockerfile, context);
    }
    if let Some(value) = dockerfile.and_then(|d| dockerfile_env(d, var)) {
        return match value.parse::<i64>() {
            Ok(port) => literal_port_problem(
                port,
                format!(
                    "The Dockerfile sets {var}={port}, the port the code listens on, but the platform calls port {routed}."
                ),
                dockerfile,
                context,
            ),
            Err(_) => Some(Finding::in_source(
                id::PORT_MISMATCH,
                Outcome::Unknown,
                format!(
                    "Could not tell which port the app listens on: the Dockerfile sets {var}={value}."
                ),
            )),
        };
    }
    match context.sets_env(var) {
        Some(false) => literal_port_problem(
            default,
            format!(
                "The code listens on {var}, or port {default} when it is unset. The deploy does not set {var}, \
                 so it listens on {default}, but the platform calls port {routed}."
            ),
            dockerfile,
            context,
        ),
        Some(true) => Some(Finding::in_source(
            id::PORT_MISMATCH,
            Outcome::Unknown,
            format!(
                "The code listens on the port in {var}, which the deploy sets; could not confirm it is {routed}."
            ),
        )),
        None if context.routes_to(default) => {
            literal_port_problem(default, String::new(), dockerfile, context)
        }
        None => Some(Finding::in_source(
            id::PORT_MISMATCH,
            Outcome::Unknown,
            format!(
                "The code listens on port {default} unless {var} is set, but the platform calls port {routed}."
            ),
        )),
    }
}

/// The value the Dockerfile's `ENV` gives `var`: `ENV VAR=value`, `ENV A=1
/// VAR=value`, or the old `ENV VAR value`. The last one wins, as in Docker.
fn dockerfile_env(dockerfile: &str, var: &str) -> Option<String> {
    dockerfile
        .lines()
        .rev()
        .filter(|line| starts_with_instruction(line, "ENV"))
        .find_map(|line| {
            let rest = line.trim_start()[3..].trim_start();
            let pairs = rest.split_whitespace().find_map(|word| {
                let (key, value) = word.split_once('=')?;
                (key == var).then(|| value.trim_matches('"').to_string())
            });
            pairs.or_else(|| {
                let (key, value) = rest.split_once(char::is_whitespace)?;
                (key == var && !key.contains('='))
                    .then(|| value.trim().trim_matches('"').to_string())
            })
        })
}

fn is_ephemeral(port: &PortUse) -> bool {
    matches!(port, PortUse::Literal(0) | PortUse::Flag { default: 0, .. })
}

/// The finding for a port the code fixes at `port`: a mismatch, or the
/// Dockerfile not mentioning the routed port, or none.
fn literal_port_problem(
    port: i64,
    mismatch: String,
    dockerfile: Option<&str>,
    context: &AnalysisContext,
) -> Option<Finding> {
    if !context.routes_to(port) {
        return Some(Finding::in_source(
            id::PORT_MISMATCH,
            Outcome::Gap,
            mismatch,
        ));
    }
    dockerfile
        .filter(|d| !declares_a_routed_port(d, context))
        .map(|_| {
            Finding::in_source(
                id::PORT_MISMATCH,
                Outcome::Unknown,
                format!(
                    "The Dockerfile does not mention the port the platform calls, {}.",
                    context.primary_port()
                ),
            )
        })
}

/// The value the Dockerfile's start command gives flag `name`: `-port 8000`,
/// `--port=8000`, or the same inside `sh -c "..."`. A flag default the start
/// command overrides is not the port the agent listens on: the platform's own
/// Go agents default `-port` to 5001 and start with `-port 8000`.
fn start_command_flag(dockerfile: &str, name: &str) -> Option<String> {
    dockerfile
        .lines()
        .filter(|line| {
            starts_with_instruction(line, "CMD") || starts_with_instruction(line, "ENTRYPOINT")
        })
        .find_map(|line| {
            let tokens = start_command_tokens(line);
            tokens.iter().enumerate().find_map(|(i, token)| {
                let flag = token
                    .strip_prefix("--")
                    .or_else(|| token.strip_prefix('-'))?;
                match flag.split_once('=') {
                    Some((key, value)) if key == name => Some(value.to_string()),
                    None if flag == name => tokens.get(i + 1).cloned(),
                    _ => None,
                }
            })
        })
}

/// The words of a `CMD` or `ENTRYPOINT` line, in exec form (`["a", "b c"]`) or
/// shell form, each argument also split on whitespace so a `sh -c` string's
/// words are seen.
fn start_command_tokens(line: &str) -> Vec<String> {
    let rest = line
        .trim_start()
        .trim_start_matches(|c: char| c.is_ascii_alphabetic())
        .trim_start();
    let arguments: Vec<String> = if rest.starts_with('[') {
        serde_json::from_str(rest).unwrap_or_default()
    } else {
        vec![rest.to_string()]
    };
    arguments
        .iter()
        .flat_map(|a| a.split_whitespace())
        .map(|word| word.trim_matches(['"', '\'']).to_string())
        .collect()
}

/// Dockerfile instructions where a port number means something. A number in a
/// `RUN` line, a comment, or a `LABEL` is not a port declaration.
const PORT_BEARING_INSTRUCTIONS: &[&str] = &["EXPOSE", "ENV", "CMD", "ENTRYPOINT"];

/// Does this Dockerfile line begin with `instruction` as a whole word?
///
/// **Case-insensitive**, because Dockerfile instruction keywords are — `expose
/// 8000` and `cmd ["python"]` build exactly the same image as the uppercase
/// spellings (verified against a real `docker build`). Matching only uppercase
/// meant a lowercase Dockerfile — valid, and written by real people — reported
/// `packaging.no_start_command`, a *blocking* gap, against a container that
/// runs perfectly well. That is the false "cannot run" PRD §9.9 exists to
/// prevent, and it was reachable with a two-character change to any agent.
///
/// The trailing-delimiter check keeps `ENVOY_ADDR=...` from reading as `ENV`,
/// and `line.get(..)` keeps a multi-byte character at the boundary from
/// panicking rather than just failing to match.
pub(crate) fn starts_with_instruction(line: &str, instruction: &str) -> bool {
    let line = line.trim_start();
    line.get(..instruction.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(instruction))
        && line
            .get(instruction.len()..)
            .is_some_and(|rest| rest.starts_with([' ', '\t', '=', '[']))
}

/// Does the Dockerfile declare a port the platform routes to, as a *whole
/// number* on an instruction where a port is meaningful?
///
/// Was `contents.contains("8000")` over the entire file, which is satisfied by
/// `EXPOSE 18000`, by `LABEL version="1.8000"`, and by any comment that happens
/// to mention the digits. Splitting on non-digits and comparing whole tokens
/// makes `18000` and `80001` distinct from `8000`.
///
/// Worth being precise about what this check is and isn't: it is only reached
/// once the code's port uses have already been checked (a mismatched
/// literal is a blocking `Gap`, an unreadable one `Unknown`). So this can only
/// ever raise an `Unknown` about the image's own declaration — it is not a line of defence against a real port mismatch,
/// and `EXPOSE` in particular is documentation under this platform, which maps
/// ports explicitly and injects `PORT` itself.
pub(crate) fn declares_a_routed_port(contents: &str, context: &AnalysisContext) -> bool {
    contents.lines().any(|line| {
        PORT_BEARING_INSTRUCTIONS
            .iter()
            .any(|instruction| starts_with_instruction(line, instruction))
            && line
                .split(|c: char| !c.is_ascii_digit())
                .filter_map(|token| token.parse::<i64>().ok())
                .any(|port| context.routes_to(port))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::{outcome, rule_ids};
    use crate::languages::python::facts_from_source as sources_from;
    use std::fs;
    use tempfile::{TempDir, tempdir};

    fn check(dir: &Path, py: &CodeFacts) -> Vec<Finding> {
        collect(dir, py, &AnalysisContext::local())
    }

    /// A Dockerfile that satisfies every non-port check, so each test isolates
    /// the behaviour it names.
    fn dir_with_dockerfile() -> TempDir {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("Dockerfile"),
            "FROM python:3.12-slim\nENV PORT=8000\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
        )
        .unwrap();
        dir
    }

    /// The port-flag outcome for a click `--port` defaulting to 5000, under
    /// a Dockerfile whose start command is `cmd`.
    fn flag_port_outcome(cmd: &str) -> Vec<Finding> {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("Dockerfile"),
            format!("FROM python:3.12-slim\nEXPOSE 8000\n{cmd}\n"),
        )
        .unwrap();
        let code =
            sources_from("@click.option(\"--port\", default=5000)\ndef main(port):\n    pass\n");
        check(dir.path(), &code)
            .into_iter()
            .filter(|f| f.rule_id == id::PORT_MISMATCH)
            .collect()
    }

    /// The platform's Go agents default `-port` to 5001 and start with
    /// `-port 8000`: the default is never the port.
    #[test]
    fn a_flag_default_the_start_command_overrides_is_not_the_port() {
        for cmd in [
            "CMD [\"python\", \"main.py\", \"--port\", \"8000\"]",
            "CMD python main.py --port=8000",
            "ENTRYPOINT [\"sh\", \"-c\", \"python main.py --port $PORT\"]",
        ] {
            assert!(flag_port_outcome(cmd).is_empty(), "{cmd}");
        }
    }

    #[test]
    fn a_flag_default_left_alone_is_the_port() {
        let findings = flag_port_outcome("CMD [\"python\", \"main.py\"]");
        assert_eq!(outcome(&findings), Outcome::Gap);
        assert!(
            findings[0]
                .detail
                .contains("-port flag defaults to port 5000")
        );
    }

    #[test]
    fn a_wrong_port_passed_by_the_start_command_is_a_gap() {
        let findings = flag_port_outcome("CMD [\"python\", \"main.py\", \"--port\", \"5000\"]");
        assert_eq!(outcome(&findings), Outcome::Gap);
        assert!(
            findings[0]
                .detail
                .contains("start command passes -port 5000")
        );
    }

    /// The port outcome for `port = os.getenv("APP_PORT") or <default>`,
    /// under `dockerfile_extra` and `context`.
    fn env_port_outcome(
        default: i64,
        dockerfile_extra: &str,
        context: &AnalysisContext,
    ) -> Vec<Finding> {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("Dockerfile"),
            format!("FROM p\nEXPOSE 8000\n{dockerfile_extra}CMD [\"python\", \"main.py\"]\n"),
        )
        .unwrap();
        let code = sources_from(&format!("port = os.getenv(\"APP_PORT\") or {default}\n"));
        collect(dir.path(), &code, context)
            .into_iter()
            .filter(|f| f.rule_id == id::PORT_MISMATCH)
            .collect()
    }

    fn deploy_setting(names: &[&str]) -> AnalysisContext {
        AnalysisContext::for_deploy(names.iter().map(|n| n.to_string()).collect(), vec![8000])
    }

    #[test]
    fn an_env_port_the_deploy_does_not_set_falls_back() {
        let findings = env_port_outcome(42424, "", &deploy_setting(&["PORT"]));
        assert_eq!(outcome(&findings), Outcome::Gap);
        assert!(findings[0].detail.contains("listens on 42424"));
        assert!(env_port_outcome(8000, "", &deploy_setting(&["PORT"])).is_empty());
    }

    #[test]
    fn an_env_port_the_deploy_sets_cannot_be_confirmed() {
        let findings = env_port_outcome(42424, "", &deploy_setting(&["PORT", "APP_PORT"]));
        assert_eq!(outcome(&findings), Outcome::Unknown);
    }

    #[test]
    fn an_env_port_set_in_the_dockerfile_takes_that_value() {
        assert!(
            env_port_outcome(42424, "ENV APP_PORT=8000\n", &deploy_setting(&["PORT"])).is_empty()
        );
        let wrong = env_port_outcome(8000, "ENV APP_PORT 9000\n", &deploy_setting(&["PORT"]));
        assert_eq!(outcome(&wrong), Outcome::Gap);
        assert!(wrong[0].detail.contains("APP_PORT=9000"));
    }

    #[test]
    fn an_env_port_in_a_local_check_is_unknown_unless_the_fallback_fits() {
        let local = AnalysisContext::local();
        assert_eq!(
            outcome(&env_port_outcome(42424, "", &local)),
            Outcome::Unknown
        );
        assert!(env_port_outcome(8000, "", &local).is_empty());
    }

    /// The platform always sets `PORT` to the port it calls.
    #[test]
    fn the_platform_port_var_is_always_right() {
        let dir = dir_with_dockerfile();
        let code = sources_from("uvicorn.run(app, port=int(os.getenv(\"PORT\", \"5000\")))\n");
        assert!(check(dir.path(), &code).is_empty());
    }

    #[test]
    fn dockerfile_env_reads_both_forms() {
        assert_eq!(
            dockerfile_env("ENV A=1 B=\"2\"\n", "B").as_deref(),
            Some("2")
        );
        assert_eq!(
            dockerfile_env("ENV B 3\nENV B=4\n", "B").as_deref(),
            Some("4")
        );
        assert_eq!(dockerfile_env("ENVOY_B=1\nRUN B=5\n", "B"), None);
    }

    #[test]
    fn start_command_flags_are_read_in_both_forms() {
        assert_eq!(
            start_command_flag("ENTRYPOINT [\"/agent\", \"-port\", \"8000\"]", "port").as_deref(),
            Some("8000")
        );
        assert_eq!(
            start_command_flag("cmd /agent --addr=:8000", "addr").as_deref(),
            Some(":8000")
        );
        assert_eq!(start_command_flag("RUN /agent -port 1", "port"), None);
        assert_eq!(
            start_command_flag("CMD [\"/agent\", \"-portal\", \"1\"]", "port"),
            None
        );
    }

    /// A missing Dockerfile does not hide the code's own problems: the user
    /// would fix one and upload again only to meet the next.
    #[test]
    fn without_a_dockerfile_the_code_is_still_checked() {
        let dir = tempdir().unwrap();
        let code = sources_from("uvicorn.run(app, host=\"127.0.0.1\", port=5000)\n");
        let findings = check(dir.path(), &code);
        assert_eq!(
            rule_ids(&findings),
            [
                id::DOCKERFILE_MISSING,
                id::BINDS_LOCALHOST_ONLY,
                id::PORT_MISMATCH
            ]
        );
        // With nothing wrong in the code, the missing Dockerfile is all.
        let fine = check(
            dir.path(),
            &sources_from("uvicorn.run(app, host=\"0.0.0.0\", port=8000)\n"),
        );
        assert_eq!(rule_ids(&fine), [id::DOCKERFILE_MISSING]);
    }

    #[test]
    fn gap_when_no_cmd_or_entrypoint() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("Dockerfile"), "FROM python:3.12-slim\n").unwrap();
        let r = check(dir.path(), &sources_from(""));
        assert_eq!(outcome(&r), Outcome::Gap);
        assert_eq!(rule_ids(&r)[0], id::NO_START_COMMAND);
    }

    #[test]
    fn gap_when_localhost_only_binding() {
        let dir = dir_with_dockerfile();
        let py = sources_from("host = \"127.0.0.1\"\n");
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Gap);
    }

    #[test]
    fn pass_when_well_formed() {
        let dir = dir_with_dockerfile();
        let py = sources_from(
            "import os\n\
             host = \"0.0.0.0\"\n\
             port = int(os.getenv(\"PORT\", \"8000\"))\n\
             uvicorn.run(app, host=host, port=port)\n",
        );
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Pass);
    }

    /// Regression for a confirmed false pass, verified against a real
    /// deployed container: a comment naming "0.0.0.0" masked a real
    /// loopback-only bind and the agent was proven unreachable.
    #[test]
    fn a_comment_mentioning_0_0_0_0_does_not_clear_a_real_localhost_only_bind() {
        let dir = dir_with_dockerfile();
        let py = sources_from(
            "# Docker containers usually expose on 0.0.0.0, but we\n\
             # deliberately restrict this one to localhost only.\n\
             host = \"127.0.0.1\"\n",
        );
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Gap);
    }

    /// The same masking via a docstring rather than a `#` comment — the
    /// variant that survived comment stripping.
    #[test]
    fn a_docstring_mentioning_0_0_0_0_does_not_clear_a_real_localhost_only_bind() {
        let dir = dir_with_dockerfile();
        let py = sources_from(
            "\"\"\"Normally we'd bind 0.0.0.0 here, but not in this build.\"\"\"\n\
             host = \"127.0.0.1\"\n",
        );
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Gap);
    }

    #[test]
    fn gap_when_app_hardcodes_a_port_via_a_run_call() {
        let dir = dir_with_dockerfile();
        let py = sources_from("uvicorn.run(app, host=\"0.0.0.0\", port=5000)\n");
        let r = check(dir.path(), &py);
        assert_eq!(outcome(&r), Outcome::Gap);
        assert_eq!(rule_ids(&r)[0], id::PORT_MISMATCH);
    }

    #[test]
    fn pass_when_hardcoded_port_matches_the_platform_default() {
        let dir = dir_with_dockerfile();
        let py = sources_from("uvicorn.run(app, host=\"0.0.0.0\", port=8000)\n");
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Pass);
    }

    /// Regression for a confirmed live defect: a real uploaded agent hardcoded
    /// its port through a click flag default and was 100% unreachable.
    #[test]
    fn gap_when_port_is_hardcoded_via_a_click_flag_default() {
        let dir = dir_with_dockerfile();
        let py = sources_from(
            "@click.option('--host', default='0.0.0.0')\n\
             @click.option('--port', 'port', default=5000)\n\
             def main(host, port):\n\
             \x20\x20\x20\x20uvicorn.run(app, host=host, port=port)\n",
        );
        let r = check(dir.path(), &py);
        assert_eq!(outcome(&r), Outcome::Gap);
        assert_eq!(rule_ids(&r)[0], id::PORT_MISMATCH);
    }

    /// The evasion that defeated the text-based version of the check: the
    /// identical bug with the decorator reformatted across several lines.
    /// A parse tree has no lines, so this now behaves identically.
    #[test]
    fn gap_when_the_click_flag_default_is_split_across_lines() {
        let dir = dir_with_dockerfile();
        let py = sources_from(
            "@click.option(\n\
             \x20\x20\x20\x20\"--port\",\n\
             \x20\x20\x20\x20\"port\",\n\
             \x20\x20\x20\x20default=5000,\n\
             )\n\
             def main(host, port):\n\
             \x20\x20\x20\x20pass\n",
        );
        let r = check(dir.path(), &py);
        assert_eq!(outcome(&r), Outcome::Gap);
        assert_eq!(rule_ids(&r)[0], id::PORT_MISMATCH);
    }

    #[test]
    fn gap_when_port_is_hardcoded_via_an_argparse_flag_default() {
        let dir = dir_with_dockerfile();
        let py = sources_from("parser.add_argument('--port', type=int, default=5000)\n");
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Gap);
    }

    /// The env-var-driven pattern every reference agent uses
    /// (`currency-agent`, `doc-reader`, `weave-coding-agent`) must never be
    /// flagged: the default is an expression, not a literal.
    #[test]
    fn pass_when_click_default_reads_the_port_env_var() {
        let dir = dir_with_dockerfile();
        let py = sources_from(
            "@click.option(\"--port\", default=int(os.environ.get(\"PORT\", \"8000\")), type=int)\n\
             def main(host, port):\n\
             \x20\x20\x20\x20uvicorn.run(app, host=host, port=port)\n",
        );
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Pass);
    }

    /// An unrelated flag's numeric default must not be read as a port.
    #[test]
    fn an_unrelated_flag_default_is_not_a_port() {
        let dir = dir_with_dockerfile();
        let py = sources_from("@click.option('--timeout', default=5000)\n");
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Pass);
    }

    /// `preferredTransport` contains "port" as a substring; under the old
    /// text scan that class of collision was a real hazard.
    #[test]
    fn a_name_merely_containing_port_is_not_a_port_binding() {
        let dir = dir_with_dockerfile();
        let py = sources_from(
            "preferredTransport = 5000\n\
             import os\n\
             report = 5000\n",
        );
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Pass);
    }

    #[test]
    fn gap_when_a_bare_port_variable_is_hardcoded() {
        let dir = dir_with_dockerfile();
        let py = sources_from("port = 9091\nuvicorn.run(app, port=port)\n");
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Gap);
    }

    /// Regression: confirmed false pass. A CLI flag default written as a
    /// *string* is every bit as hardcoded as a bare integer, and reading only
    /// the integer form let a mismatched port through as clean.
    #[test]
    fn gap_when_the_port_flag_default_is_a_quoted_number() {
        let dir = dir_with_dockerfile();
        let py = sources_from(
            "@click.option(\"--port\", default=\"5000\")\n\
             def main(port):\n\
             \x20\x20\x20\x20uvicorn.run(app, host=\"0.0.0.0\", port=int(port))\n",
        );
        let r = check(dir.path(), &py);
        assert_eq!(outcome(&r), Outcome::Gap);
        assert_eq!(rule_ids(&r)[0], id::PORT_MISMATCH);
    }

    /// Regression: confirmed false pass. Which positional argument is the port
    /// depends on the callee's signature, which this parse cannot know — so
    /// the honest answer is `Unknown`, never `Pass`.
    #[test]
    fn unknown_when_a_port_like_number_is_passed_positionally() {
        let dir = dir_with_dockerfile();
        let py = sources_from("uvicorn.run(app, \"0.0.0.0\", 5000)\n");
        let r = check(dir.path(), &py);
        assert_eq!(outcome(&r), Outcome::Unknown);
        assert_eq!(rule_ids(&r)[0], id::PORT_MISMATCH);
    }

    /// Regression: confirmed false pass. `**CONFIG` may carry the port, so
    /// the absence of a `port=` kwarg proves nothing.
    #[test]
    fn unknown_when_the_server_call_forwards_a_kwargs_splat() {
        let dir = dir_with_dockerfile();
        let py = sources_from(
            "CONFIG = {\"host\": \"0.0.0.0\", \"port\": 5000}\n\
             uvicorn.run(app, **CONFIG)\n",
        );
        let r = check(dir.path(), &py);
        assert_eq!(outcome(&r), Outcome::Unknown);
        assert_eq!(rule_ids(&r)[0], id::PORT_MISMATCH);
    }

    /// A small positional integer is far more likely a worker count than a
    /// port, and must not be mistaken for one.
    #[test]
    fn a_small_positional_integer_is_not_treated_as_a_port() {
        let dir = dir_with_dockerfile();
        let py = sources_from(
            "import os\n\
             uvicorn.run(app, workers=4, host=\"0.0.0.0\", port=int(os.getenv(\"PORT\", \"8000\")))\n",
        );
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Pass);
    }

    /// Regression: the declaration check was `contents.contains("8000")` over
    /// the whole file, so `EXPOSE 18000` satisfied it. Whole-token matching on
    /// port-bearing instructions only.
    #[test]
    fn a_longer_port_number_does_not_satisfy_the_default_port_declaration() {
        for (dockerfile, expected) in [
            ("FROM p\nEXPOSE 8000\nCMD [\"python\"]\n", true),
            ("FROM p\nENV PORT=8000\nCMD [\"python\"]\n", true),
            ("FROM p\nCMD [\"uvicorn\", \"--port\", \"8000\"]\n", true),
            // Dockerfile keywords are case-insensitive; these build fine.
            ("FROM p\nexpose 8000\ncmd [\"python\"]\n", true),
            ("FROM p\nEnv PORT=8000\nCMD [\"python\"]\n", true),
            // Tabs and multiple ports on one EXPOSE are both legal.
            ("FROM p\nEXPOSE\t8000\nCMD [\"python\"]\n", true),
            ("FROM p\nEXPOSE 9000 8000\nCMD [\"python\"]\n", true),
            // The substring collisions the old check could not tell apart.
            ("FROM p\nEXPOSE 18000\nCMD [\"python\"]\n", false),
            ("FROM p\nEXPOSE 80001\nCMD [\"python\"]\n", false),
            (
                "FROM p\n# listens on 8000 eventually\nCMD [\"python\"]\n",
                false,
            ),
            ("FROM p\nLABEL v=\"1.8000\"\nCMD [\"python\"]\n", false),
            ("FROM p\nRUN echo 8000 > /tmp/x\nCMD [\"python\"]\n", false),
            // `ENVOY_ADDR` is not the `ENV` instruction.
            ("FROM p\nENVOY_ADDR=8000\nCMD [\"python\"]\n", false),
        ] {
            assert_eq!(
                super::declares_a_routed_port(dockerfile, &AnalysisContext::local()),
                expected,
                "{dockerfile}"
            );
        }
    }

    /// Regression for a *pre-existing* false blocking gap, found while probing
    /// the case-sensitivity of the port check next door and confirmed against a
    /// real `docker build`: a lowercase `cmd` is valid Dockerfile syntax, but
    /// the CMD/ENTRYPOINT scan matched uppercase only, so a working agent was
    /// told it "has nothing to run and would exit immediately on start" — a
    /// blocking gap, reachable by a two-character change to any agent.
    #[test]
    fn a_lowercase_cmd_is_still_a_cmd() {
        for dockerfile in [
            "FROM p\ncmd [\"python\", \"main.py\"]\n",
            "FROM p\nCmd [\"python\", \"main.py\"]\n",
            "FROM p\nentrypoint [\"/agent\"]\n",
            "FROM p\n  cmd [\"python\"]\n",
        ] {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join("Dockerfile"), dockerfile).unwrap();
            let r = check(dir.path(), &sources_from("host = \"0.0.0.0\"\n"));
            assert!(
                !rule_ids(&r).contains(&id::NO_START_COMMAND),
                "{dockerfile}"
            );
        }
    }

    /// ...but a line merely *containing* the keyword is not an instruction.
    #[test]
    fn a_word_containing_cmd_is_not_a_cmd_instruction() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("Dockerfile"),
            "FROM p\nRUN CMDLINE_TOOL --entrypointish\n",
        )
        .unwrap();
        assert_eq!(
            rule_ids(&check(dir.path(), &sources_from("")))[0],
            id::NO_START_COMMAND,
            "a substring match must not satisfy the CMD check"
        );
    }

    /// The end-to-end consequence: an env-driven app whose Dockerfile only
    /// mentions a look-alike port no longer reaches a confident `Pass`.
    #[test]
    fn an_exposed_lookalike_port_no_longer_clears_the_declaration_warning() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("Dockerfile"),
            "FROM python:3.12-slim\nEXPOSE 18000\nCMD [\"python\", \"main.py\"]\n",
        )
        .unwrap();
        let py = sources_from(
            "import os\n\
             uvicorn.run(app, host=\"0.0.0.0\", port=int(os.getenv(\"PORT\", \"8000\")))\n",
        );
        let r = check(dir.path(), &py);
        assert_eq!(outcome(&r), Outcome::Unknown);
        assert_eq!(rule_ids(&r)[0], id::PORT_MISMATCH);
    }

    /// A loopback address that is plainly not the bind target (a CORS
    /// allowlist entry) alongside a real `0.0.0.0` bind must not be a gap.
    #[test]
    fn a_loopback_entry_beside_a_real_wildcard_bind_is_not_a_gap() {
        let dir = dir_with_dockerfile();
        let py = sources_from(
            "import os\n\
             CORS_ALLOWED = [\"http://127.0.0.1:3000\"]\n\
             uvicorn.run(app, host=\"0.0.0.0\", port=int(os.getenv(\"PORT\", \"8000\")))\n",
        );
        assert_eq!(outcome(&check(dir.path(), &py)), Outcome::Pass);
    }

    #[test]
    fn a_missing_dockerfile_is_the_dockerfile_rule() {
        let dir = tempdir().unwrap();
        let r = check(dir.path(), &sources_from(""));
        assert_eq!(rule_ids(&r), [id::DOCKERFILE_MISSING]);
        assert_eq!(outcome(&r), Outcome::Gap);
    }

    /// Each rule is reported, not only the first one found, so a developer
    /// fixes everything in one pass instead of one problem per upload.
    #[test]
    fn every_independent_problem_is_reported() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("Dockerfile"), "FROM python:3.12-slim\n").unwrap();
        let py = sources_from("uvicorn.run(app, host=\"127.0.0.1\", port=5000)\n");
        assert_eq!(
            rule_ids(&check(dir.path(), &py)),
            [
                id::NO_START_COMMAND,
                id::BINDS_LOCALHOST_ONLY,
                id::PORT_MISMATCH
            ]
        );
    }

    /// The port comes from the agent's declaration, not a fixed 8000.
    #[test]
    fn a_declared_port_is_the_one_checked() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("Dockerfile"),
            "FROM p\nEXPOSE 9000\nCMD [\"python\", \"main.py\"]\n",
        )
        .unwrap();
        let context = AnalysisContext::for_deploy(Default::default(), vec![9000]);
        let matching = sources_from("uvicorn.run(app, host=\"0.0.0.0\", port=9000)\n");
        assert!(collect(dir.path(), &matching, &context).is_empty());

        let default_port = sources_from("uvicorn.run(app, host=\"0.0.0.0\", port=8000)\n");
        let findings = collect(dir.path(), &default_port, &context);
        assert_eq!(rule_ids(&findings), [id::PORT_MISMATCH]);
        assert!(
            findings[0].detail.contains("calls port 9000"),
            "{}",
            findings[0].detail
        );
    }

    /// The finding points at the line a developer must change.
    #[test]
    fn a_hardcoded_port_finding_points_at_its_line() {
        let dir = dir_with_dockerfile();
        let py = sources_from("import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=5000)\n");
        let findings = check(dir.path(), &py);
        let at = findings[0].location.as_ref().expect("located");
        assert_eq!((at.file.as_str(), at.line), ("main.py", 2));
        assert!(at.snippet.contains("port=5000"), "{}", at.snippet);
    }

    /// Regression: four of the platform's own agents (`crewai`, `google-adk`,
    /// `langchain`, `openai`) read as unable to run because of CORS entries.
    #[test]
    fn a_cors_origin_on_loopback_is_not_a_bind() {
        let dir = dir_with_dockerfile();
        let py = sources_from("ORIGINS = [\"http://127.0.0.1:3000\", \"http://localhost:4000\"]\n");
        assert!(check(dir.path(), &py).is_empty());
    }

    /// The same agents default `--host` to `localhost`, and their Dockerfile
    /// passes `--host 0.0.0.0`.
    #[test]
    fn the_start_command_overrides_a_localhost_flag_default() {
        let py = sources_from(
            "@click.option(\"--host\", \"host\", default=\"localhost\")\n\
             def main(host):\n\
             \x20\x20\x20\x20uvicorn.run(app, host=host, port=8000)\n",
        );
        let without = tempdir().unwrap();
        fs::write(
            without.path().join("Dockerfile"),
            "FROM p\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
        )
        .unwrap();
        assert_eq!(
            rule_ids(&check(without.path(), &py)),
            [id::BINDS_LOCALHOST_ONLY]
        );

        let with = tempdir().unwrap();
        fs::write(
            with.path().join("Dockerfile"),
            "FROM p\nEXPOSE 8000\nCMD [\"python\", \"main.py\", \"--host\", \"0.0.0.0\"]\n",
        )
        .unwrap();
        assert!(check(with.path(), &py).is_empty());
    }

    #[test]
    fn localhost_by_name_and_ipv6_loopback_are_binds() {
        for host in ["localhost", "::1"] {
            let dir = dir_with_dockerfile();
            let py = sources_from(&format!("uvicorn.run(app, host=\"{host}\", port=8000)\n"));
            assert_eq!(
                rule_ids(&check(dir.path(), &py)),
                [id::BINDS_LOCALHOST_ONLY],
                "{host}"
            );
        }
    }
}
