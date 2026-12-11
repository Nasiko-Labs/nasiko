use crate::facts::{CodeFacts, LogSink};
use crate::rules::id;
use crate::schema::{Finding, Outcome};

/// The platform collects a container's stdout and stderr, so a log that goes
/// only to a file inside the container is lost with it.
///
/// Fires only on evidence: a file handler (or `basicConfig(filename=...)`)
/// with no stream handler anywhere. An agent that only uses `print()`, or
/// logs with the default handlers, writes to the terminal and gets no
/// finding — "no logging found" is not a problem the platform has.
pub fn collect(code: &CodeFacts) -> Vec<Finding> {
    file_only_logging(code).into_iter().collect()
}

fn file_only_logging(code: &CodeFacts) -> Option<Finding> {
    let file_sink = code.log_sinks.iter().find_map(|sink| match &sink.value {
        LogSink::File(handler) => Some((handler, &sink.at)),
        LogSink::Stream => None,
    });
    let (handler, at) = file_sink?;
    if code
        .log_sinks
        .iter()
        .any(|sink| sink.value == LogSink::Stream)
    {
        return None;
    }
    // A stream handler may sit in the part of the source that did not parse.
    let outcome = if code.read_completely() {
        Outcome::Gap
    } else {
        Outcome::Unknown
    };
    Some(
        Finding::in_source(
            id::LOGGING_FILE_ONLY,
            outcome,
            format!("The code logs to a file ({handler}) and never to stdout or stderr."),
        )
        .at(at.clone()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::outcome;
    use crate::languages::python::facts_from_source as sources_from;

    #[test]
    fn a_file_handler_with_no_stream_handler_is_file_only() {
        let src = "import logging\n\
                   logger = logging.getLogger(__name__)\n\
                   logger.addHandler(logging.FileHandler(\"/tmp/agent.log\"))\n";
        let findings = collect(&sources_from(src));
        assert_eq!(outcome(&findings), Outcome::Gap);
        assert!(findings[0].detail.contains("logging.FileHandler"));
    }

    #[test]
    fn basic_config_with_a_filename_is_file_only() {
        let src = "import logging\nlogging.basicConfig(filename=\"agent.log\")\n";
        assert_eq!(outcome(&collect(&sources_from(src))), Outcome::Gap);
    }

    #[test]
    fn a_rotating_handler_imported_by_name_is_file_only() {
        let src = "from logging.handlers import RotatingFileHandler\n\
                   handler = RotatingFileHandler(\"agent.log\")\n";
        assert_eq!(outcome(&collect(&sources_from(src))), Outcome::Gap);
    }

    /// A file copy beside a terminal copy loses nothing.
    #[test]
    fn a_file_handler_beside_a_stream_handler_is_fine() {
        let src = "import logging\n\
                   logger = logging.getLogger(__name__)\n\
                   logger.addHandler(logging.FileHandler(\"agent.log\"))\n\
                   logger.addHandler(logging.StreamHandler())\n";
        assert!(collect(&sources_from(src)).is_empty());
    }

    #[test]
    fn basic_config_without_a_filename_logs_to_stderr() {
        let src = "import logging\n\
                   logging.basicConfig(level=logging.INFO)\n\
                   logging.getLogger().addHandler(logging.FileHandler(\"agent.log\"))\n";
        assert!(collect(&sources_from(src)).is_empty());
    }

    /// The PRD's own example: an agent that only uses `print()` gets no
    /// logging finding.
    #[test]
    fn print_only_and_default_logging_get_no_finding() {
        for src in [
            "print('hello')\n",
            "import logging\nlogger = logging.getLogger(__name__)\nlogger.info('x')\n",
            "import structlog\nlog = structlog.get_logger()\nlog.info(\"starting\")\n",
        ] {
            assert!(collect(&sources_from(src)).is_empty(), "{src}");
        }
    }

    /// A comment or docstring naming a file handler is not a handler.
    #[test]
    fn a_docstring_mentioning_a_file_handler_is_not_one() {
        let src = "def f():\n\
                   \x20\x20\x20\x20\"\"\"Could use logging.FileHandler('x.log') later.\"\"\"\n\
                   \x20\x20\x20\x20pass\n";
        assert!(collect(&sources_from(src)).is_empty());
    }

    /// A stream handler might be in the part that did not parse.
    #[test]
    fn unparsed_source_makes_file_only_unknown() {
        let src = "import logging\n\
                   logging.FileHandler(\"agent.log\")\n\
                   def broken(:\n";
        assert_eq!(outcome(&collect(&sources_from(src))), Outcome::Unknown);
    }
}
