//! Reading a Dockerfile for the places a fix changes: the start command, the
//! line before it, and whether the image copies the agent's folder in.

use crate::collectors::packaging::starts_with_instruction;

/// One Dockerfile line, and where it starts in the file.
struct Line<'a> {
    start: usize,
    text: &'a str,
}

fn lines(dockerfile: &str) -> impl Iterator<Item = Line<'_>> {
    let mut start = 0;
    dockerfile.split_inclusive('\n').map(move |text| {
        let line = Line { start, text };
        start += text.len();
        line
    })
}

fn is_start_command(text: &str) -> bool {
    starts_with_instruction(text, "CMD") || starts_with_instruction(text, "ENTRYPOINT")
}

/// Where the first `CMD` or `ENTRYPOINT` line starts: a line inserted here
/// runs while the image is built, before the agent starts.
pub(crate) fn before_start_command(dockerfile: &str) -> Option<usize> {
    lines(dockerfile)
        .find(|line| is_start_command(line.text))
        .map(|line| line.start)
}

/// Where to insert a launcher so it runs the agent's command: after the
/// keyword of the `ENTRYPOINT` (the process Docker runs), else of the last
/// `CMD`, inside the `[` of an exec form. Returns the position and whether the
/// form is exec (`["a", "b"]`) or shell (`a b`).
pub(crate) fn launcher_position(dockerfile: &str) -> Option<(usize, bool)> {
    let all: Vec<Line> = lines(dockerfile).collect();
    let line = all
        .iter()
        .rev()
        .find(|line| starts_with_instruction(line.text, "ENTRYPOINT"))
        .or_else(|| {
            all.iter()
                .rev()
                .find(|line| starts_with_instruction(line.text, "CMD"))
        })?;
    let keyword_end = line.text.len() - line.text.trim_start().len()
        + line
            .text
            .trim_start()
            .find(|c: char| !c.is_ascii_alphabetic())?;
    let after_keyword = &line.text[keyword_end..];
    let arguments = keyword_end + (after_keyword.len() - after_keyword.trim_start().len());
    let exec = line.text[arguments..].starts_with('[');
    let at = if exec { arguments + 1 } else { arguments };
    Some((line.start + at, exec))
}

/// The image copies the whole build context in (`COPY . .`, `ADD ./ /app`),
/// so a start command naming one of the agent's files finds it.
pub(crate) fn copies_the_agent(dockerfile: &str) -> bool {
    lines(dockerfile).any(|line| {
        if !(starts_with_instruction(line.text, "COPY")
            || starts_with_instruction(line.text, "ADD"))
        {
            return false;
        }
        let arguments: Vec<&str> = line
            .text
            .split_whitespace()
            .skip(1)
            .filter(|word| !word.starts_with("--"))
            .collect();
        // The last argument is the destination; the rest are sources.
        let sources = &arguments[..arguments.len().saturating_sub(1)];
        sources.iter().any(|word| *word == "." || *word == "./")
    })
}

/// A `RUN` line whose command contains `needle`.
pub(crate) fn runs(dockerfile: &str, needle: &str) -> bool {
    lines(dockerfile)
        .any(|line| starts_with_instruction(line.text, "RUN") && line.text.contains(needle))
}

/// The Dockerfile sets `name` with `ENV`.
pub(crate) fn sets_env(dockerfile: &str, name: &str) -> bool {
    lines(dockerfile).any(|line| {
        starts_with_instruction(line.text, "ENV")
            && line.text.trim_start()[3..]
                .trim_start()
                .split(['=', ' ', '\t'])
                .next()
                == Some(name)
    })
}

/// Text that appends `instruction` as the last line.
pub(crate) fn appended(dockerfile: &str, instruction: &str) -> String {
    if dockerfile.is_empty() || dockerfile.ends_with('\n') {
        format!("{instruction}\n")
    } else {
        format!("\n{instruction}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_launcher_goes_inside_an_exec_form_and_before_a_shell_form() {
        let exec = "FROM p\nCMD [\"python\", \"main.py\"]\n";
        let (at, is_exec) = launcher_position(exec).unwrap();
        assert!(is_exec);
        assert_eq!(&exec[at..at + 8], "\"python\"");

        let shell = "FROM p\ncmd   python main.py\n";
        let (at, is_exec) = launcher_position(shell).unwrap();
        assert!(!is_exec);
        assert_eq!(&shell[at..], "python main.py\n");
    }

    #[test]
    fn an_entrypoint_is_wrapped_rather_than_its_cmd() {
        let text = "FROM p\nENTRYPOINT [\"node\"]\nCMD [\"index.js\"]\n";
        let (at, _) = launcher_position(text).unwrap();
        assert_eq!(&text[at..at + 6], "\"node\"");
    }

    #[test]
    fn a_line_goes_before_the_first_start_command() {
        let text = "FROM p\nRUN x\nCMD [\"a\"]\n";
        assert_eq!(before_start_command(text), Some(text.find("CMD").unwrap()));
        assert_eq!(before_start_command("FROM p\n"), None);
    }

    #[test]
    fn copying_the_folder_is_told_from_copying_one_file() {
        assert!(copies_the_agent("FROM p\nCOPY . .\n"));
        assert!(copies_the_agent("FROM p\nCOPY --chown=a:b ./ /app\n"));
        assert!(!copies_the_agent("FROM p\nCOPY requirements.txt .\n"));
    }

    #[test]
    fn env_and_run_lines_are_read() {
        let text = "FROM p\nENV NODE_OPTIONS=\"--x\"\nRUN npm ci\n";
        assert!(sets_env(text, "NODE_OPTIONS"));
        assert!(!sets_env(text, "NODE"));
        assert!(runs(text, "npm ci"));
    }

    #[test]
    fn appending_keeps_one_newline_between_lines() {
        assert_eq!(appended("FROM p", "CMD x"), "\nCMD x\n");
        assert_eq!(appended("FROM p\n", "CMD x"), "CMD x\n");
    }
}
