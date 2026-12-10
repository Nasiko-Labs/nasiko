//! Where a `cd` leaves the shell, so a relative path later in the same command line is read from
//! there and not from where the line began.
//!
//! This follows the directory the way the line is written, assuming each `cd` succeeds. It says
//! "unknown" (`None`) wherever the text does not settle it: a `cd` with no argument, to `-`, to a
//! variable or a glob, or to a home directory. `pushd` and `popd` are not followed.

use std::path::{Path, PathBuf};

use super::{SAFE, anchor, names_no_place, resolve_path};

/// The directory the shell is in after `cd args` from `base`; `None` when that cannot be told.
pub(super) fn after_cd(base: Option<&Path>, args: &[&str]) -> Option<PathBuf> {
    let target = cd_target(args)?;
    if names_no_place(Path::new(target)) || target.contains(['$', '`', '*', '?', '[']) {
        return None;
    }
    let from = if target.starts_with('/') {
        PathBuf::from(target)
    } else {
        anchor(target, base?)
    };
    Some(resolve_path(&from, &SAFE))
}

/// What `cd` is given, past its options (`-L`, `-P`, `-e`, `-@`, `--`). `None` for a bare `cd`
/// (home) and for `cd -` (the previous directory): neither is a place this can name.
fn cd_target<'a>(args: &[&'a str]) -> Option<&'a str> {
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        match arg {
            "-L" | "-P" | "-e" | "-@" => {}
            "--" => return args.next(),
            "-" => return None,
            target => return Some(target),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(base: &str, args: &[&str]) -> Option<String> {
        after_cd(Some(Path::new(base)), args).map(|p| p.display().to_string())
    }

    #[test]
    fn a_relative_target_is_read_from_the_base_and_an_absolute_one_replaces_it() {
        assert_eq!(
            after("/workspace", &["sub"]).as_deref(),
            Some("/workspace/sub")
        );
        assert_eq!(
            after("/workspace/a", &["../b"]).as_deref(),
            Some("/workspace/b")
        );
        assert_eq!(after("/workspace/a", &["/etc"]).as_deref(), Some("/etc"));
        assert_eq!(
            after("/workspace", &["./x/./y/"]).as_deref(),
            Some("/workspace/x/y")
        );
        assert_eq!(after("/workspace", &[".."]).as_deref(), Some("/"));
        assert_eq!(
            after("/", &[".."]).as_deref(),
            Some("/"),
            "there is nothing above the root"
        );
    }

    #[test]
    fn options_are_skipped_and_a_double_dash_ends_them() {
        assert_eq!(after("/w", &["-P", "x"]).as_deref(), Some("/w/x"));
        assert_eq!(after("/w", &["-L", "-e", "x"]).as_deref(), Some("/w/x"));
        assert_eq!(after("/w", &["--", "x"]).as_deref(), Some("/w/x"));
        assert_eq!(after("/w", &["--", "-odd"]).as_deref(), Some("/w/-odd"));
    }

    #[test]
    fn what_the_text_does_not_settle_is_unknown() {
        for args in [
            &[][..],
            &["-"],
            &["-P"],
            &["~"],
            &["~/x"],
            &["$DIR"],
            &["a/$B"],
            &["`pwd`"],
            &["src/*"],
            &["d?"],
            &["[ab]"],
        ] {
            assert_eq!(after("/workspace", args), None, "{args:?}");
        }
        assert_eq!(
            after_cd(None, &["sub"]),
            None,
            "relative to an unknown directory"
        );
        assert_eq!(
            after_cd(None, &["/workspace/x"]).as_deref(),
            Some(Path::new("/workspace/x")),
            "an absolute target does not need one"
        );
    }
}
