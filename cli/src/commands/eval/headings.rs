//! The titles of the run report's sections, and the table rows a note points at. The report
//! prints them and the "Not read" notes name them, from these same constants, so a note never
//! sends the reader to a section that has been renamed.

pub const HOW_IT_WORKED: &str = "How it worked";
/// A row of the [`HOW_IT_WORKED`] table: tries that wrote more than
/// [`nasiko_evals::method::REWORK_RATIO`] (2) times the lines they kept, or kept none. More
/// than twice what it kept is more than half of what it wrote thrown away.
pub const THREW_AWAY_MOST: &str =
    "Tries that threw away over half of what they wrote, or kept none";
/// A row of the [`HOW_IT_WORKED`] table: attempts that changed files without an edit tool, so
/// whether they tested after their last change cannot be told.
pub const CHANGED_WITHOUT_EDIT_TOOL: &str = "Changed files without an edit tool (cannot tell)";
pub const BY_KIND_OF_TASK: &str = "By kind of task";
pub const PER_TASK: &str = "Per task";
pub const CHANGES_TO_EXISTING_TESTS: &str = "Changes to tests that were already there";
