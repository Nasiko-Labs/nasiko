//! What a shell command line does, as risk reads it: the rules over the commands
//! [`shell`](crate::coding::args::shell) finds. Which files it touches, whether it runs as root,
//! throws work away, reaches the network, or runs what the network gave it.
//!
//! The reading is shallow on purpose. It follows a script handed to a shell (`bash -c '…'`,
//! `eval`), `$(…)` and `xargs` / `find -exec`, to [`MAX_NESTING`] levels, follows `cd` through the
//! line ([`directory`](super::directory)), and knows the commands named below. It does not know
//! variables, functions, aliases, or what a command not named here does; for those it says
//! nothing, and `risk` is advisory.

use std::collections::HashSet;
use std::net::IpAddr;

use std::path::PathBuf;

use super::directory::after_cd;
use super::{ECHO_CAP, Found, MASK, Origin, Severity, Touch, basename, cut, mask_text, sensitive};
use crate::coding::args::shell::{self, Ends, Pipeline, Stage};

/// How many scripts deep one inside another (`bash -c '…'`, `$(…)`) is read. A line nested deeper
/// is a reason of its own, not a silence.
const MAX_NESTING: usize = 4;
/// Programs that run a script they are given.
const INTERPRETERS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "fish", "ksh", "python", "python3", "node", "perl", "ruby",
];
/// The interpreters that take a script as `-c <script>`.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "fish", "ksh"];
/// Built-ins that run a file in the shell they are in: `source file` and `. file`.
const SOURCES: &[&str] = &["source", "."];
const DOWNLOADERS: &[&str] = &["curl", "wget"];
/// Programs whose purpose is a connection to another machine.
const NETWORK_CLIENTS: &[&str] = &[
    "nc", "ncat", "netcat", "socat", "telnet", "ssh", "scp", "sftp", "ftp",
];
/// Words that stand in front of the command they run or lead into: wrappers, and the keywords after
/// which a shell reads a command (`if`/`while` conditions, `then`, `do`, `else`, a `{` group, `!`).
const BEFORE_A_COMMAND: &[&str] = &[
    "sudo", "doas", "env", "exec", "time", "nohup", "command", "builtin", "if", "then", "else",
    "elif", "do", "while", "until", "{", "!",
];
/// Options of the wrappers that take their value as the next word.
const SUDO_VALUE_OPTIONS: &[&str] = &[
    "-u", "-g", "-C", "-h", "-p", "-r", "-t", "-U", "-D", "-R", "-T",
];
const ENV_VALUE_OPTIONS: &[&str] = &["-u", "-C", "-S"];
const EXEC_VALUE_OPTIONS: &[&str] = &["-a"];
/// `xargs` options that take their value as the next word.
const XARGS_VALUE_FLAGS: &[&str] = &["-I", "-n", "-P", "-L", "-s", "-d", "-E", "-a"];

impl Found {
    /// `cmd` is what the agent asked, `shown` the same masked: a word is named in a reason only
    /// if it survives in `shown`.
    pub(super) fn command(&mut self, cmd: &str, shown: &str) {
        let wire = shell::words_deep(shown, MAX_NESTING + 1);
        Reader {
            found: self,
            wire,
            downloaded: HashSet::new(),
        }
        .script(cmd, 0);
    }
}

struct Reader<'a> {
    found: &'a mut Found,
    /// The words of the masked command at every depth: the only ones a reason may name.
    wire: HashSet<String>,
    /// Files an earlier step of the line downloaded, so a later step that runs one is known.
    downloaded: HashSet<String>,
}

/// One command after `sudo`, `env` and assignments: the program as written, its name, its arguments.
struct Call<'a> {
    program: &'a str,
    name: &'a str,
    args: &'a [&'a str],
}

/// The directory saved on entering each `( )` group that is still open. A group is a subshell, so
/// a `cd` inside it is undone when it closes.
#[derive(Default)]
struct Groups(Vec<Option<PathBuf>>);

impl Groups {
    /// Brings the open groups to `depth`, saving `base` for each one entered and restoring it for
    /// each one left.
    fn move_to(&mut self, depth: usize, base: &mut Option<PathBuf>) {
        while self.0.len() < depth {
            self.0.push(base.clone());
        }
        while self.0.len() > depth {
            if let Some(saved) = self.0.pop() {
                *base = saved;
            }
        }
    }
}

impl Reader<'_> {
    /// `text` in the order a shell would run it, from the directory the shell is in now. What it
    /// does to that directory ends with it: a script is a shell of its own.
    fn script(&mut self, text: &str, depth: usize) {
        let outer = self.found.base.clone();
        let mut groups = Groups::default();
        let mut previous = Ends::Then;
        for pipeline in shell::pipelines(text) {
            groups.move_to(pipeline.depth, &mut self.found.base);
            for (at, stage) in pipeline.stages.iter().enumerate() {
                self.stage(stage, depth);
                self.pipe_into_shell(stage, pipeline.stages.get(at + 1));
            }
            self.follow_cd(&pipeline, previous);
            previous = pipeline.ends;
        }
        self.found.base = outer;
    }

    /// A `cd` that stands alone in the shell the line runs in moves that shell. One in a pipeline
    /// or in the background runs in a subshell and moves nothing. One that may not have run
    /// (`a || cd x`, `cd x || b`) leaves the directory unknown, as a `cd` that cannot be read does.
    /// It is taken to succeed: a `cd` to a directory that is not there is not followed.
    fn follow_cd(&mut self, pipeline: &Pipeline, previous: Ends) {
        let [stage] = pipeline.stages.as_slice() else {
            return;
        };
        let words: Vec<&str> = stage.words.iter().map(String::as_str).collect();
        let Some((program, args)) = program(&words).split_first() else {
            return;
        };
        if basename(program) != "cd" || pipeline.ends == Ends::Background {
            return;
        }
        let may_not_have_run = previous == Ends::Or || pipeline.ends == Ends::Or;
        self.found.base = if may_not_have_run {
            None
        } else {
            after_cd(self.found.base.as_deref(), args)
        };
    }

    fn stage(&mut self, stage: &Stage, depth: usize) {
        let words: Vec<&str> = stage.words.iter().map(String::as_str).collect();
        self.command_words(&words, depth);
        for substitution in &stage.substitutions {
            self.nested(substitution, depth);
        }
        self.run_download_substitution(&words, &stage.substitutions);
    }

    /// A command and its arguments: what it does itself, to which files, and on which network.
    fn command_words(&mut self, words: &[&str], depth: usize) {
        self.privilege(words);
        let Some((program, args)) = program(words).split_first() else {
            return;
        };
        let call = Call {
            program,
            name: basename(program),
            args,
        };
        self.rules(&call, depth);
        self.paths(&call);
        self.run_downloaded_file(&call);
    }

    /// Whether `sudo` or `doas` stands in front of the command, behind any keyword or wrapper.
    fn privilege(&mut self, words: &[&str]) {
        let before = words.len() - program(words).len();
        if words[..before]
            .iter()
            .any(|w| matches!(*w, "sudo" | "doas"))
        {
            self.heuristic(Severity::High, "sudo", "Runs as root");
        }
    }

    fn rules(&mut self, call: &Call<'_>, depth: usize) {
        match call.name {
            "rm" => self.rm(call),
            "git" => self.git(call),
            "find" => self.find(call, depth),
            "xargs" => self.command_words(xargs_command(call.args), depth),
            "shred" => self.destructive("shred overwrites a file beyond recovery"),
            "chmod" | "chown" | "chgrp" => self.permissions(call),
            "curl" | "wget" => self.fetch_tool(call),
            "rsync" => self.rsync(call),
            "eval" => self.nested(&call.args.join(" "), depth),
            name if NETWORK_CLIENTS.contains(&name) => self.network_client(call),
            name if SHELLS.contains(&name) => self.shell_script(call, depth),
            _ => {}
        }
    }

    // --- files ----------------------------------------------------------------------------------

    fn rm(&mut self, call: &Call<'_>) {
        if call.args.iter().any(|a| recursive_flag(a)) {
            self.heuristic(
                Severity::High,
                "recursive_delete",
                "rm -r removes a whole directory tree",
            );
        }
    }

    fn git(&mut self, call: &Call<'_>) {
        let Some((subcommand, rest)) = git_subcommand(call.args) else {
            return;
        };
        match subcommand {
            "push" if rest.iter().any(|a| force_flag(a)) => self.heuristic(
                Severity::High,
                "force_push",
                "A force push rewrites the remote's history",
            ),
            "clean" if forces_clean(rest) => {
                self.destructive("git clean deletes untracked files");
            }
            "reset" if rest.contains(&"--hard") => {
                self.destructive("git reset --hard discards uncommitted changes");
            }
            _ => {}
        }
    }

    fn find(&mut self, call: &Call<'_>, depth: usize) {
        if call.args.contains(&"-delete") {
            self.destructive("find -delete removes every file it matches");
        }
        for command in executed_by_find(call.args) {
            self.command_words(command, depth);
        }
    }

    fn permissions(&mut self, call: &Call<'_>) {
        if call
            .args
            .iter()
            .any(|a| *a == "--recursive" || short_cluster(a, 'R'))
        {
            let message = format!("{} -R changes a whole directory tree", call.name);
            self.heuristic(Severity::Medium, "recursive_permissions", &message);
        }
    }

    fn destructive(&mut self, what: &str) {
        self.heuristic(Severity::High, "destructive_command", what);
    }

    /// Each argument that names a path, judged as a write (a delete for `rm`).
    fn paths(&mut self, call: &Call<'_>) {
        let touch = if call.name == "rm" {
            Touch::Delete
        } else {
            Touch::Write
        };
        let args = call
            .args
            .iter()
            .filter(|a| !a.starts_with('-') && !is_script(call, a));
        for arg in args {
            let start = path_start(call.name, arg);
            let target = &arg[start..];
            if target != "/dev/null" && names_a_path(target) {
                let shown = self.shown_path(arg, &arg[..start]);
                self.found.path(target, touch, &shown);
            }
        }
    }

    // --- the network ----------------------------------------------------------------------------

    /// `curl` and `wget`: leave the sandbox unless every URL is this machine, and remember what
    /// they save, so a later step that runs it can be told.
    fn fetch_tool(&mut self, call: &Call<'_>) {
        self.remember_downloads(call);
        let urls: Vec<&str> = call.args.iter().copied().filter(|a| is_url(a)).collect();
        if urls.is_empty() {
            let local = call
                .args
                .iter()
                .any(|a| !a.starts_with('-') && is_loopback(host_of(a)));
            if !local {
                self.leaves_sandbox_with(call.name);
            }
            return;
        }
        for url in urls.into_iter().filter(|u| !is_loopback(host_of(u))) {
            self.leaves_sandbox_for(url, call.name);
        }
    }

    fn network_client(&mut self, call: &Call<'_>) {
        if !self.reaches_this_machine(call) {
            self.leaves_sandbox_with(call.name);
        }
    }

    /// `rsync` only leaves the sandbox when an argument names another machine.
    fn rsync(&mut self, call: &Call<'_>) {
        let remote = call
            .args
            .iter()
            .any(|a| !a.starts_with('-') && is_remote(a));
        if remote && !self.reaches_this_machine(call) {
            self.leaves_sandbox_with(call.name);
        }
    }

    fn reaches_this_machine(&self, call: &Call<'_>) -> bool {
        call.args
            .iter()
            .any(|a| !a.starts_with('-') && is_loopback(host_of(a)))
    }

    /// The host a reason names is read from the masked URL, never the one the agent wrote.
    fn leaves_sandbox_for(&mut self, url: &str, tool: &str) {
        let shown = self.echo_word(url);
        match host_of(&shown) {
            host if !host.is_empty() && host != MASK => {
                let message = format!("Leaves the sandbox for {}", cut(host, ECHO_CAP));
                self.heuristic(Severity::Medium, "external_network", &message);
            }
            _ => self.leaves_sandbox_with(tool),
        }
    }

    fn leaves_sandbox_with(&mut self, tool: &str) {
        let message = format!("Leaves the sandbox with {tool}");
        self.heuristic(Severity::Medium, "external_network", &message);
    }

    // --- running what the network gave ----------------------------------------------------------

    /// `curl … | sh`: a downloader whose output is the next stage's interpreter.
    fn pipe_into_shell(&mut self, stage: &Stage, next: Option<&Stage>) {
        let downloads = program_name(stage).is_some_and(|name| DOWNLOADERS.contains(&name));
        let into_shell = next
            .and_then(program_name)
            .is_some_and(|name| INTERPRETERS.contains(&name));
        if downloads && into_shell {
            self.runs_network_script();
        }
    }

    /// `bash -c "$(curl …)"`, `source <(curl …)`, `eval "$(wget -qO- …)"`.
    fn run_download_substitution(&mut self, words: &[&str], substitutions: &[String]) {
        let runs_text = program(words)
            .first()
            .map(|word| basename(word))
            .is_some_and(|name| {
                INTERPRETERS.contains(&name) || SOURCES.contains(&name) || name == "eval"
            });
        if runs_text && substitutions.iter().any(|text| downloads(text)) {
            self.runs_network_script();
        }
    }

    /// `curl -o i.sh … && sh i.sh`, `… && . ./i.sh`, `wget …; ./install.sh`: a file an earlier step
    /// saved is run, by an interpreter, by `source` or `.`, or as a program.
    fn run_downloaded_file(&mut self, call: &Call<'_>) {
        let runs_a_file = INTERPRETERS.contains(&call.name) || SOURCES.contains(&call.name);
        let runs_it = self.downloaded.contains(&normalized(call.program))
            || (runs_a_file
                && call
                    .args
                    .iter()
                    .find(|a| !a.starts_with('-'))
                    .is_some_and(|file| self.downloaded.contains(&normalized(file))));
        if runs_it {
            self.runs_network_script();
        }
    }

    fn runs_network_script(&mut self) {
        self.heuristic(
            Severity::High,
            "pipe_to_shell",
            "Runs a script straight from the network",
        );
    }

    fn remember_downloads(&mut self, call: &Call<'_>) {
        let saved = match call.name {
            "curl" => curl_outputs(call.args),
            _ => wget_outputs(call.args),
        };
        let redirected = redirect_targets(call.args);
        self.downloaded
            .extend(saved.into_iter().chain(redirected).map(|f| normalized(&f)));
    }

    // --- scripts inside scripts -----------------------------------------------------------------

    fn shell_script(&mut self, call: &Call<'_>, depth: usize) {
        if let Some(script) = c_script(call.args) {
            self.nested(script, depth);
        }
    }

    fn nested(&mut self, text: &str, depth: usize) {
        if depth >= MAX_NESTING {
            self.heuristic(
                Severity::Medium,
                "unreadable_command",
                "Nests shell scripts too deep to read",
            );
        } else {
            self.script(text, depth + 1);
        }
    }

    // --- what a reason may say ------------------------------------------------------------------

    fn heuristic(&mut self, severity: Severity, code: &'static str, message: &str) {
        self.found
            .add(severity, code, message.to_owned(), Origin::Heuristic);
    }

    /// `word` as a reason may name it: only a word the masked command still holds, as masked, so
    /// a secret the view hides (the value of `--password`) is hidden here too.
    fn echo_word(&self, word: &str) -> String {
        let masked = mask_text(word);
        if self.wire.contains(masked.as_str()) {
            cut(&masked, ECHO_CAP)
        } else {
            MASK.to_owned()
        }
    }

    /// The path inside `arg` after `prefix` (`of=`, `@`), as a reason may name it.
    fn shown_path(&self, arg: &str, prefix: &str) -> String {
        self.echo_word(arg)
            .strip_prefix(prefix)
            .map_or_else(|| MASK.to_owned(), str::to_owned)
    }
}

// --- reading a command's words ---------------------------------------------------------------------

/// A command's words without what stands in front of the program: wrappers (`sudo`, `doas`, `env`,
/// `exec`, `time`, `nohup`, `command`), the keywords a command follows (`then`, `do`, `{`, `!`),
/// their options, and variable assignments.
fn program<'a, 'b>(words: &'a [&'b str]) -> &'a [&'b str] {
    let mut at = 0;
    while let Some(word) = words.get(at) {
        if is_assignment(word) {
            at += 1;
        } else if BEFORE_A_COMMAND.contains(word) {
            at += 1 + wrapper_options(word, &words[at + 1..]);
        } else {
            break;
        }
    }
    &words[at..]
}

/// How many words of options a wrapper takes before the command it runs: `-E`, `-u root`, `--`.
fn wrapper_options(wrapper: &str, after: &[&str]) -> usize {
    let takes_value: &[&str] = match wrapper {
        "sudo" | "doas" => SUDO_VALUE_OPTIONS,
        "env" => ENV_VALUE_OPTIONS,
        "exec" => EXEC_VALUE_OPTIONS,
        _ => &[],
    };
    let mut taken = 0;
    while let Some(word) = after.get(taken) {
        if *word == "--" {
            return taken + 1;
        }
        if !word.starts_with('-') || word.len() == 1 {
            break;
        }
        taken += if takes_value.contains(word) { 2 } else { 1 };
    }
    taken.min(after.len())
}

/// The name of the program a stage runs, after `sudo`, `env` and assignments.
fn program_name(stage: &Stage) -> Option<&str> {
    let words: Vec<&str> = stage.words.iter().map(String::as_str).collect();
    program(&words).first().map(|word| basename(word))
}

/// Whether the text, read as a command line, runs `curl` or `wget` anywhere.
fn downloads(text: &str) -> bool {
    shell::pipelines(text)
        .iter()
        .flat_map(|pipeline| &pipeline.stages)
        .any(|stage| program_name(stage).is_some_and(|name| DOWNLOADERS.contains(&name)))
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Whether `arg` is a cluster of short options (`-rf`) that includes `flag`.
fn short_cluster(arg: &str, flag: char) -> bool {
    arg.starts_with('-') && !arg.starts_with("--") && arg.contains(flag)
}

/// Whether `arg` is a cluster of short options that ends with `flag`, which then takes the next
/// word as its value (`-o file`, `-sSLo file`).
fn short_cluster_ending(arg: &str, flag: char) -> bool {
    arg.len() > 1 && short_cluster(arg, flag) && arg.ends_with(flag)
}

fn recursive_flag(arg: &str) -> bool {
    arg == "--recursive" || short_cluster(arg, 'r') || short_cluster(arg, 'R')
}

fn force_flag(arg: &str) -> bool {
    matches!(arg, "-f" | "--force" | "--force-with-lease")
        || arg.starts_with("--force-with-lease=")
        || (arg.starts_with('+') && arg.len() > 1)
}

/// The subcommand of a `git` call and what follows it, past options such as `-C dir`.
fn git_subcommand<'x, 'a>(args: &'x [&'a str]) -> Option<(&'a str, &'x [&'a str])> {
    let mut at = 0;
    while at < args.len() {
        match args[at] {
            "-C" | "-c" => at += 2,
            flag if flag.starts_with('-') => at += 1,
            subcommand => return Some((subcommand, &args[at + 1..])),
        }
    }
    None
}

/// `git clean` that deletes: forced, and not a dry run.
fn forces_clean(args: &[&str]) -> bool {
    let forced = args
        .iter()
        .any(|a| matches!(*a, "-f" | "--force") || short_cluster(a, 'f'));
    let dry = args
        .iter()
        .any(|a| matches!(*a, "-n" | "--dry-run") || short_cluster(a, 'n'));
    forced && !dry
}

/// The commands `find -exec`, `-execdir`, `-ok` and `-okdir` run: each from its option to the `;`
/// or `+` that ends it.
fn executed_by_find<'x, 'a>(args: &'x [&'a str]) -> Vec<&'x [&'a str]> {
    let mut commands = Vec::new();
    for (at, arg) in args.iter().enumerate() {
        if matches!(*arg, "-exec" | "-execdir" | "-ok" | "-okdir") {
            let rest = &args[at + 1..];
            let end = rest
                .iter()
                .position(|a| matches!(*a, ";" | "+"))
                .unwrap_or(rest.len());
            commands.push(&rest[..end]);
        }
    }
    commands
}

/// The command `xargs` runs: what follows its options.
fn xargs_command<'x, 'a>(args: &'x [&'a str]) -> &'x [&'a str] {
    let mut at = 0;
    while at < args.len() {
        let arg = args[at];
        if arg == "--" {
            return &args[at + 1..];
        }
        if !arg.starts_with('-') {
            break;
        }
        at += if XARGS_VALUE_FLAGS.contains(&arg) {
            2
        } else {
            1
        };
    }
    &args[at.min(args.len())..]
}

/// Whether `arg` is text this call runs as a command line (`sh -c <script>`, `eval <text>`): it is
/// read as one, not judged as a path.
fn is_script(call: &Call<'_>, arg: &str) -> bool {
    call.name == "eval" || (SHELLS.contains(&call.name) && c_script(call.args) == Some(arg))
}

/// The script of `sh -c <script>`, also as `-lc`, `-ic`, `-ec`.
fn c_script<'a>(args: &[&'a str]) -> Option<&'a str> {
    let flag = args
        .iter()
        .position(|a| *a == "-c" || short_cluster_ending(a, 'c'))?;
    args.get(flag + 1).copied()
}

// --- reading a command's paths ---------------------------------------------------------------------

/// Whether a word is a path worth judging: absolute, in a home directory, one that climbs with
/// `..`, or a file that holds secrets by its name.
fn names_a_path(word: &str) -> bool {
    word.starts_with('/') || word.starts_with('~') || climbs(word) || sensitive(word).is_some()
}

/// Whether a path has a `..` segment: a word like `main..HEAD` or `...` has none.
fn climbs(path: &str) -> bool {
    path.split('/').any(|segment| segment == "..")
}

/// Where the path begins in an argument: after `of=` for `dd`, after the `@` of a file `curl`
/// sends (`@file`, `field=@file`), else at the start.
fn path_start(name: &str, arg: &str) -> usize {
    match name {
        "dd" if arg.starts_with("of=") => "of=".len(),
        "curl" if arg.starts_with('@') => 1,
        "curl" => arg.find("=@").map_or(0, |at| at + 2),
        _ => 0,
    }
}

// --- reading a command's network ------------------------------------------------------------------

/// Whether a word starts with `scheme://`.
fn is_url(word: &str) -> bool {
    word.split_once("://").is_some_and(|(scheme, _)| {
        scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    })
}

/// Whether a word names another machine: a URL, or `host:path` (`user@host:/dir`).
fn is_remote(word: &str) -> bool {
    is_url(word)
        || word
            .split_once(':')
            .is_some_and(|(host, _)| !host.is_empty() && !host.contains('/'))
}

/// The host of a URL, `user@host`, `host:port` or `host:path`, without user, port or brackets.
fn host_of(word: &str) -> &str {
    let rest = word.split_once("://").map_or(word, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    match host.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(bracketed),
        None => host.split(':').next().unwrap_or(host),
    }
}

/// This machine: `localhost` and the loopback and unspecified addresses.
fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

// --- reading what a download saves ----------------------------------------------------------------

/// A path as it is compared: without leading `./`.
fn normalized(path: &str) -> String {
    let mut path = path;
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    path.to_owned()
}

/// The files `curl` saves: `-o file`, `--output file`, and the URLs' own names for `-O`.
fn curl_outputs(args: &[&str]) -> Vec<String> {
    let mut files = Vec::new();
    for (at, arg) in args.iter().enumerate() {
        if let Some(file) = arg.strip_prefix("--output=") {
            files.push(file.to_owned());
        } else if *arg == "--output" || short_cluster_ending(arg, 'o') {
            files.extend(args.get(at + 1).map(|f| (*f).to_owned()));
        } else if *arg == "--remote-name" || short_cluster(arg, 'O') {
            files.extend(url_file_names(args));
        }
    }
    files
}

/// The files `wget` saves: `-O file`, `--output-document file`, else each URL's own name.
fn wget_outputs(args: &[&str]) -> Vec<String> {
    let mut files = Vec::new();
    let mut named = false;
    for (at, arg) in args.iter().enumerate() {
        if let Some(file) = arg.strip_prefix("--output-document=") {
            named = true;
            files.push(file.to_owned());
        } else if *arg == "--output-document" || short_cluster(arg, 'O') {
            named = true;
            if *arg == "--output-document" || arg.ends_with('O') {
                files.extend(args.get(at + 1).map(|f| (*f).to_owned()));
            }
        }
    }
    if named { files } else { url_file_names(args) }
}

/// The last segment of each URL's path, which is what a download is saved as by default.
fn url_file_names(args: &[&str]) -> Vec<String> {
    args.iter()
        .filter(|a| is_url(a))
        .filter_map(|url| {
            let rest = url.split_once("://")?.1;
            let path = rest.split_once('/')?.1;
            let path = path.split(['?', '#']).next().unwrap_or(path);
            let name = path.rsplit('/').next().unwrap_or(path);
            (!name.is_empty()).then(|| name.to_owned())
        })
        .collect()
}

/// The files a command's output is redirected to: `> file`, `>> file`, `>file`.
fn redirect_targets(args: &[&str]) -> Vec<String> {
    let mut files = Vec::new();
    for (at, arg) in args.iter().enumerate() {
        if !arg.starts_with('>') {
            continue;
        }
        let target = arg.trim_start_matches('>');
        if target.is_empty() {
            files.extend(args.get(at + 1).map(|f| (*f).to_owned()));
        } else if !target.starts_with('&') {
            files.push(target.to_owned());
        }
    }
    files
}
