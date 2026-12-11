//! Python source extracted from a real parse tree, not a text scan. The
//! reader (`super`) turns what this finds into language-neutral facts.
//!
//! Every collector in this crate used to search raw source text for marker
//! substrings. That produced one defect class over and over: *the text looked
//! like X but meant Y* — a comment mentioning `TracerProvider()`, a docstring
//! naming `0.0.0.0`, `preferredTransport` matching a search for `port`, a
//! `default=5000` that moved to the next line when the file was reformatted.
//! Each fix closed one spelling and left the next one open, because a
//! substring search has no concept of *code versus not-code*.
//!
//! Parsing removes that class by construction rather than by patching:
//! comments and docstrings are distinct node kinds that never appear as
//! calls, and a parse tree is indifferent to line breaks and whitespace.
//!
//! tree-sitter (rather than a pure-Python-AST crate) specifically for error
//! tolerance — see the dependency note in the workspace `Cargo.toml`. X-ray
//! reads arbitrary uploaded source, so a syntax error or an unfamiliar
//! language version must degrade to a partial tree, never blind the whole
//! analysis. `parse_ok` records whether the tree came back clean so a
//! collector can choose `Unknown` over a confident claim when it didn't.

use tree_sitter::{Node, Parser};

use crate::facts::{Fact, locate};
use crate::schema::Location;

/// A literal value in an argument or assignment position. Only the two kinds
/// any collector actually reasons about are modelled; everything else is
/// deliberately opaque, because "this was some expression we did not
/// evaluate" is the honest answer and must never read as a known value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Int(i64),
    Str(String),
    /// The literal `None`.
    ///
    /// Distinguished from `Other` because for a defaulted call it is the one
    /// value that is *not* a fallback: `os.getenv("K", None)` behaves exactly
    /// like `os.getenv("K")`, so a collector counting arity to decide "does this
    /// read have a default" would otherwise treat the two differently.
    None,
    /// An env var with a number to fall back to:
    /// `int(os.getenv("APP_PORT", "5000"))`, `os.getenv("APP_PORT") or 5000`.
    EnvDefault {
        var: String,
        default: i64,
    },
    /// A variable, call, f-string, or any other non-literal expression.
    Other,
}

impl Literal {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Literal::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Literal::Str(s) => Some(s),
            _ => None,
        }
    }

    /// An integer value whether it was written as one or quoted — a CLI flag's
    /// `default="5000"` is as much a hardcoded port as `default=5000`, and
    /// reading only the bare-integer form was a confirmed false pass.
    pub fn as_int_lenient(&self) -> Option<i64> {
        match self {
            Literal::Int(n) => Some(*n),
            Literal::Str(s) => s.trim().parse().ok(),
            Literal::None | Literal::EnvDefault { .. } | Literal::Other => None,
        }
    }

    /// Is this a value a caller could actually fall back to? `None` is written
    /// like a default but supplies nothing, which is why it isn't one.
    pub fn is_usable_default(&self) -> bool {
        !matches!(self, Literal::None)
    }
}

/// One call site, with its callee resolved to a dotted path
/// (`uvicorn.run`, `logging.getLogger`, `AgentCard`).
#[derive(Debug, Clone)]
pub struct CallInfo {
    pub callee: String,
    pub positional: Vec<Literal>,
    pub kwargs: Vec<(String, Literal)>,
    /// True when the call forwards `**kwargs` / `*args`. Any keyword this call
    /// receives may then come from a value this parse cannot see, so a
    /// collector must treat "the kwarg isn't here" as *unknown* rather than
    /// *absent* — confirmed false pass: `uvicorn.run(app, **CONFIG)` with a
    /// mismatched port in `CONFIG` read as clean.
    pub has_splat: bool,
    pub at: Location,
}

impl CallInfo {
    /// The final segment of the dotted callee — `run` for `uvicorn.run`.
    /// Collectors match on this when the receiver is irrelevant or unknowable
    /// (`app.run` vs `uvicorn.run` vs `self._server.run`).
    pub fn callee_tail(&self) -> &str {
        self.callee.rsplit('.').next().unwrap_or(&self.callee)
    }

    pub fn kwarg(&self, name: &str) -> Option<&Literal> {
        self.kwargs.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }
}

/// A `name = <literal>` binding.
#[derive(Debug, Clone)]
pub struct Assignment {
    pub name: String,
    pub value: Literal,
    pub at: Location,
}

/// Facts extracted from one parsed `.py` file.
#[derive(Debug, Default)]
pub struct PyFile {
    /// Relative to the agent root.
    pub path: String,
    /// Dotted module paths from `import x.y` and `from x.y import z`.
    pub imports: Vec<String>,
    /// Names bound by `from x import Y` — the *original* `Y`s, so
    /// "was this type imported at all" is answerable regardless of aliasing.
    pub imported_names: Vec<String>,
    /// `(original, local)` for every import binding, so a type imported under
    /// an alias can still be matched at its call sites. `from a2a.types import
    /// AgentCard as Card` records `("AgentCard", "Card")`; an unaliased import
    /// records the name twice. Without this, an aliased constructor call was a
    /// confirmed false gap — the import was found, the call was not.
    pub import_aliases: Vec<(String, String)>,
    pub calls: Vec<CallInfo>,
    /// String literals used as *values*. Docstrings and other bare string
    /// statements are excluded: a string that is its own statement can never
    /// be a host address being passed to a bind call or an env var name, so
    /// including them is pure false-positive surface.
    pub strings: Vec<Fact<String>>,
    /// `name = <literal>` bindings at any scope.
    pub assignments: Vec<Assignment>,
    /// Subscript reads of the environment — `os.environ["FOO"]`.
    pub env_subscripts: Vec<Fact<String>>,
    /// Containers bound at module level, shared by every request the process
    /// serves: `SESSIONS = {}`, `history = []`, `cache = defaultdict(list)`.
    pub module_containers: Vec<Fact<String>>,
    /// Writes, inside a function, into a container named by a bare
    /// identifier: `SESSIONS[key] = v`, `history.append(m)`.
    pub function_writes: Vec<Fact<String>>,
    /// False when the parse tree contains error nodes.
    pub parse_ok: bool,
}

/// Facts across every `.py` file in an agent's source tree. Collectors work
/// against this rather than raw text.
#[derive(Debug, Default)]
pub struct PySources {
    pub files: Vec<PyFile>,
}

impl PySources {
    /// True when any file imports a module whose dotted path starts with
    /// `prefix` — `imports_prefixed("opentelemetry")` matches
    /// `opentelemetry.sdk.trace`. Segment-aware, so it never matches a
    /// module merely *containing* the prefix as a substring.
    pub fn imports_prefixed(&self, prefix: &str) -> bool {
        self.files.iter().any(|f| {
            f.imports
                .iter()
                .any(|m| m == prefix || m.starts_with(&format!("{prefix}.")))
        })
    }

    /// The first call that constructs `original` after importing it —
    /// matching the call against whatever local name the import bound it to,
    /// so `from a2a.types import AgentCard as Card` followed by `Card(...)`
    /// counts exactly like the unaliased form.
    pub fn imported_and_called(&self, original: &str) -> Option<&CallInfo> {
        let locals: Vec<&str> = self
            .files
            .iter()
            .flat_map(|f| f.import_aliases.iter())
            .filter(|(orig, _)| orig == original)
            .map(|(_, local)| local.as_str())
            .collect();
        self.calls().find(|c| {
            locals
                .iter()
                .any(|local| c.callee == *local || c.callee_tail() == *local)
        })
    }

    /// The local names bound, in any file, to imports of `originals` — an
    /// unaliased import binds the name itself.
    pub fn local_names_for(&self, originals: &[&str]) -> Vec<&str> {
        self.files
            .iter()
            .flat_map(|f| f.import_aliases.iter())
            .filter(|(original, _)| originals.contains(&original.as_str()))
            .map(|(_, local)| local.as_str())
            .collect()
    }

    /// True when any file *calls* something whose dotted path is exactly
    /// `name`, or whose final segment is `name`. A class definition, a
    /// comment, and a docstring are all different node kinds and can never
    /// satisfy this — which is the whole point of parsing.
    pub fn calls_named(&self, name: &str) -> bool {
        self.calls()
            .any(|c| c.callee == name || c.callee_tail() == name)
    }

    pub fn calls_any_named(&self, names: &[&str]) -> bool {
        names.iter().any(|n| self.calls_named(n))
    }

    pub fn calls(&self) -> impl Iterator<Item = &CallInfo> {
        self.files.iter().flat_map(|f| f.calls.iter())
    }

    /// Every string literal used as a value, across all files — docstrings
    /// and bare string statements excluded.
    pub fn strings(&self) -> impl Iterator<Item = &Fact<String>> {
        self.files.iter().flat_map(|f| f.strings.iter())
    }

    pub fn assignments(&self) -> impl Iterator<Item = &Assignment> {
        self.files.iter().flat_map(|f| f.assignments.iter())
    }

    pub fn env_subscripts(&self) -> impl Iterator<Item = &Fact<String>> {
        self.files.iter().flat_map(|f| f.env_subscripts.iter())
    }
}

/// Parses one Python source file (`path` relative to the agent root).
/// Returns `None` only when the parser itself cannot be constructed (a
/// build/linkage problem, not a source problem) — a file that fails to parse
/// still yields a `PyFile` carrying whatever the partial tree held, with
/// `parse_ok: false`.
pub fn parse_python(path: &str, source: &str) -> Option<PyFile> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();

    let mut out = PyFile {
        path: path.to_string(),
        parse_ok: !root.has_error(),
        ..Default::default()
    };
    let src = Src { path, text: source };
    walk_tree(root, &src, &mut out);
    Some(out)
}

/// The file being walked: its text, and its path for locations.
struct Src<'a> {
    path: &'a str,
    text: &'a str,
}

impl Src<'_> {
    fn bytes(&self) -> &[u8] {
        self.text.as_bytes()
    }

    fn at(&self, node: Node) -> Location {
        locate(self.path, self.text, node.start_byte(), node.end_byte())
    }
}

/// Pre-order traversal over an explicit worklist rather than by recursion.
///
/// Nesting depth in uploaded source is chosen by whoever wrote the file, and a
/// recursive walk consumed one stack frame per level: measured to abort the
/// process at ~2000 nested parentheses (or a 2000-term `+` chain, which is a
/// realistic shape in generated code) and ~1000 nested calls, against the 2 MiB
/// stack tokio gives its blocking pool — where the server runs `analyze`. A
/// stack overflow is `SIGABRT`, **not** a catchable panic, so the `spawn_blocking`
/// error arm could never have degraded it to `cannot_run`: the whole control
/// plane died. Depth now costs heap, which is bounded by the archive size the
/// upload path already limits.
///
/// Children are pushed reversed so pop order reproduces the recursive version's
/// pre-order exactly — several collectors act on the *first* match they find, so
/// visit order is part of the observable behaviour.
///
/// Each node carries the scope it sits in, worked out on the way down: asking
/// tree-sitter for a node's parents walks from the root every time, which is
/// quadratic on exactly the deeply nested files this walk must survive.
fn walk_tree(root: Node, src: &Src, out: &mut PyFile) {
    let mut pending = vec![(root, Scope::Module)];
    let mut children: Vec<Node> = Vec::new();
    while let Some((node, scope)) = pending.pop() {
        visit(node, scope, src, out);
        let child_scope = match node.kind() {
            "function_definition" | "lambda" => Scope::Function,
            "class_definition" => Scope::Class,
            _ => scope,
        };
        children.clear();
        let mut cursor = node.walk();
        children.extend(node.named_children(&mut cursor));
        pending.extend(children.iter().rev().map(|child| (*child, child_scope)));
    }
}

/// Where a statement runs: once at import (module, class body) or on every
/// call (function).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Module,
    Class,
    Function,
}

fn visit(node: Node, scope: Scope, src: &Src, out: &mut PyFile) {
    match node.kind() {
        "import_statement" | "import_from_statement" | "future_import_statement" => {
            collect_import(node, src, out);
        }
        "call" => {
            collect_call(node, src, out);
            if scope == Scope::Function {
                collect_mutating_call(node, src, out);
            }
        }
        "assignment" => {
            collect_assignment(node, src, out);
            collect_shared_state(node, scope, src, out);
        }
        "augmented_assignment" => collect_shared_state(node, scope, src, out),
        "subscript" => collect_env_subscript(node, src, out),
        "string" => {
            // A string that *is* a statement (a docstring, or a stray string
            // expression) is never a value the program uses. Excluding it here
            // is what stops a docstring naming `0.0.0.0` or `/data/state.json`
            // from reading as real code.
            let is_bare_statement = node
                .parent()
                .is_some_and(|p| p.kind() == "expression_statement");
            if !is_bare_statement && let Some(value) = string_content(node, src.bytes()) {
                out.strings.push(Fact {
                    value,
                    at: src.at(node),
                });
            }
        }
        _ => {}
    }
}

/// `import a.b.c` / `import a.b as x` / `from a.b import C, D`.
fn collect_import(node: Node, src: &Src, out: &mut PyFile) {
    if node.kind() == "import_from_statement" {
        if let Some(m) = node.child_by_field_name("module_name")
            && let Some(path) = dotted_text(m, src.bytes())
        {
            out.imports.push(path);
        }
        // Every `name:` field is an imported binding. `from x import *` has a
        // `wildcard_import` child instead and contributes no name.
        let mut cursor = node.walk();
        for child in node.children_by_field_name("name", &mut cursor) {
            if let Some((original, local)) = imported_binding(child, src.bytes()) {
                out.imported_names.push(original.clone());
                out.import_aliases.push((original, local));
            }
        }
        return;
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "dotted_name" => {
                if let Some(path) = dotted_text(child, src.bytes()) {
                    out.imports.push(path);
                }
            }
            "aliased_import" => {
                if let Some(name) = child.child_by_field_name("name")
                    && let Some(path) = dotted_text(name, src.bytes())
                {
                    out.imports.push(path);
                }
            }
            _ => {}
        }
    }
}

/// `(original, local)` for a `from x import Y` / `from x import Y as Z` entry.
fn imported_binding(node: Node, src: &[u8]) -> Option<(String, String)> {
    match node.kind() {
        "dotted_name" => {
            let n = dotted_text(node, src)?;
            Some((n.clone(), n))
        }
        "aliased_import" => {
            let original = dotted_text(node.child_by_field_name("name")?, src)?;
            let local = node
                .child_by_field_name("alias")
                .and_then(|a| node_text(a, src))
                .unwrap_or_else(|| original.clone());
            Some((original, local))
        }
        _ => None,
    }
}

fn collect_call(node: Node, src: &Src, out: &mut PyFile) {
    let Some(func) = node.child_by_field_name("function") else {
        return;
    };
    // A callee we can't resolve to a dotted path (a call on a subscript or an
    // expression result) is skipped rather than guessed at.
    let Some(callee) = dotted_text(func, src.bytes()) else {
        return;
    };

    let mut info = CallInfo {
        callee,
        positional: Vec::new(),
        kwargs: Vec::new(),
        has_splat: false,
        at: src.at(node),
    };

    if let Some(args) = node.child_by_field_name("arguments") {
        let mut cursor = args.walk();
        for arg in args.named_children(&mut cursor) {
            if matches!(arg.kind(), "dictionary_splat" | "list_splat") {
                info.has_splat = true;
            } else if arg.kind() == "keyword_argument" {
                let name = arg
                    .child_by_field_name("name")
                    .and_then(|n| node_text(n, src.bytes()));
                let value = arg
                    .child_by_field_name("value")
                    .map(|v| literal_of(v, src.bytes()))
                    .unwrap_or(Literal::Other);
                if let Some(name) = name {
                    info.kwargs.push((name, value));
                }
            } else {
                info.positional.push(literal_of(arg, src.bytes()));
            }
        }
    }

    out.calls.push(info);
}

fn collect_assignment(node: Node, src: &Src, out: &mut PyFile) {
    let Some(left) = node.child_by_field_name("left") else {
        return;
    };
    // Only plain `name = ...` bindings; tuple/attribute targets carry no
    // single name a collector could key on.
    if left.kind() != "identifier" {
        return;
    }
    let Some(name) = node_text(left, src.bytes()) else {
        return;
    };
    let value = node
        .child_by_field_name("right")
        .map(|r| literal_of(r, src.bytes()))
        .unwrap_or(Literal::Other);
    out.assignments.push(Assignment {
        name,
        value,
        at: src.at(node),
    });
}

/// Constructors that make an empty or filled container.
const CONTAINER_CONSTRUCTORS: &[&str] = &[
    "dict",
    "list",
    "set",
    "defaultdict",
    "OrderedDict",
    "deque",
    "Counter",
];

/// Methods that change the container they are called on.
const MUTATING_METHODS: &[&str] = &[
    "append",
    "extend",
    "insert",
    "update",
    "setdefault",
    "add",
    "appendleft",
    "__setitem__",
];

/// A module-level `NAME = <container>`, or a function's `NAME[...] = ...` /
/// `NAME[...] += ...`.
fn collect_shared_state(node: Node, scope: Scope, src: &Src, out: &mut PyFile) {
    let Some(left) = node.child_by_field_name("left") else {
        return;
    };
    match scope {
        Scope::Module if left.kind() == "identifier" => {
            let is_container = node
                .child_by_field_name("right")
                .is_some_and(|right| is_container(right, src));
            if is_container && let Some(name) = node_text(left, src.bytes()) {
                out.module_containers.push(Fact {
                    value: name,
                    at: src.at(node),
                });
            }
        }
        Scope::Function if left.kind() == "subscript" => {
            if let Some(target) = left.child_by_field_name("value")
                && target.kind() == "identifier"
                && let Some(name) = node_text(target, src.bytes())
            {
                out.function_writes.push(Fact {
                    value: name,
                    at: src.at(node),
                });
            }
        }
        _ => {}
    }
}

fn is_container(node: Node, src: &Src) -> bool {
    match node.kind() {
        "dictionary"
        | "list"
        | "set"
        | "dictionary_comprehension"
        | "list_comprehension"
        | "set_comprehension" => true,
        "call" => node
            .child_by_field_name("function")
            .and_then(|f| dotted_text(f, src.bytes()))
            .is_some_and(|callee| {
                let tail = callee.rsplit('.').next().unwrap_or(&callee);
                CONTAINER_CONSTRUCTORS.contains(&tail)
            }),
        _ => false,
    }
}

/// `NAME.append(...)` and the other mutating methods, called on a bare name.
fn collect_mutating_call(node: Node, src: &Src, out: &mut PyFile) {
    let Some(func) = node.child_by_field_name("function") else {
        return;
    };
    if func.kind() != "attribute" {
        return;
    }
    let mutates = func
        .child_by_field_name("attribute")
        .and_then(|a| node_text(a, src.bytes()))
        .is_some_and(|method| MUTATING_METHODS.contains(&method.as_str()));
    if mutates
        && let Some(target) = func.child_by_field_name("object")
        && target.kind() == "identifier"
        && let Some(name) = node_text(target, src.bytes())
    {
        out.function_writes.push(Fact {
            value: name,
            at: src.at(node),
        });
    }
}

/// `os.environ["FOO"]` — a read of the environment that isn't a call, so
/// `collect_call` never sees it.
fn collect_env_subscript(node: Node, src: &Src, out: &mut PyFile) {
    let Some(value) = node.child_by_field_name("value") else {
        return;
    };
    let Some(path) = dotted_text(value, src.bytes()) else {
        return;
    };
    if path != "os.environ" && path != "environ" {
        return;
    }
    if let Some(idx) = node.child_by_field_name("subscript")
        && idx.kind() == "string"
        && let Some(key) = string_content(idx, src.bytes())
    {
        out.env_subscripts.push(Fact {
            value: key,
            at: src.at(node),
        });
    }
}

/// Unary operators stack linearly (`-5`, `--5`, `-~5`), so this peels them in a
/// loop instead of recursing — an arbitrarily long stack of them is one more
/// shape that must not reach the stack limit. Each level flips the sign, which
/// is exactly what the recursive version did.
fn literal_of(node: Node, src: &[u8]) -> Literal {
    env_default(node, src).unwrap_or_else(|| plain_literal(node, src))
}

/// Calls that only convert a value: `int(os.getenv(...))`.
const CONVERSIONS: &[&str] = &["int", "str", "float"];

/// Calls that read an env var with an optional default.
const ENV_DEFAULT_CALLS: &[&str] = &["os.getenv", "getenv", "os.environ.get", "environ.get"];

/// `os.getenv("X", "5000")` and `os.getenv("X") or 5000`, through any
/// conversions, when the default is a number. The default is read as a
/// plain literal, so a default that is itself an env read never nests.
fn env_default(node: Node, src: &[u8]) -> Option<Literal> {
    let mut current = node;
    // Conversions stack linearly; a few levels is all real code writes.
    for _ in 0..3 {
        let is_conversion = current.kind() == "call"
            && current
                .child_by_field_name("function")
                .and_then(|f| dotted_text(f, src))
                .is_some_and(|c| CONVERSIONS.contains(&c.as_str()));
        if !is_conversion {
            break;
        }
        current = current.child_by_field_name("arguments")?.named_child(0)?;
    }
    let (read, default) = match current.kind() {
        "call" => (current, None),
        "boolean_operator"
            if current
                .child_by_field_name("operator")
                .and_then(|o| node_text(o, src))
                .as_deref()
                == Some("or") =>
        {
            (
                current.child_by_field_name("left")?,
                current.child_by_field_name("right"),
            )
        }
        _ => return None,
    };
    let callee = dotted_text(read.child_by_field_name("function")?, src)?;
    if !ENV_DEFAULT_CALLS.contains(&callee.as_str()) {
        return None;
    }
    let args = read.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let mut positional = Vec::new();
    let mut keyword_default = None;
    for arg in args.named_children(&mut cursor) {
        if arg.kind() == "keyword_argument" {
            if arg
                .child_by_field_name("name")
                .and_then(|n| node_text(n, src))
                .as_deref()
                == Some("default")
            {
                keyword_default = arg.child_by_field_name("value");
            }
        } else if arg.kind() != "comment" {
            positional.push(arg);
        }
    }
    let var = plain_literal(*positional.first()?, src)
        .as_str()?
        .to_string();
    let default = default
        .or_else(|| positional.get(1).copied())
        .or(keyword_default)?;
    let default = plain_literal(default, src).as_int_lenient()?;
    Some(Literal::EnvDefault { var, default })
}

/// A literal written out: a number, a string or `None`.
fn plain_literal(node: Node, src: &[u8]) -> Literal {
    let mut current = node;
    let mut negated = false;
    while current.kind() == "unary_operator" {
        let Some(argument) = current.child_by_field_name("argument") else {
            return Literal::Other;
        };
        negated = !negated;
        current = argument;
    }

    match current.kind() {
        "integer" => node_text(current, src)
            .and_then(|t| t.parse::<i64>().ok())
            .map(|n| Literal::Int(if negated { -n } else { n }))
            .unwrap_or(Literal::Other),
        // A negated string is not a value; only the bare form is.
        "string" if !negated => string_content(current, src)
            .map(Literal::Str)
            .unwrap_or(Literal::Other),
        "none" if !negated => Literal::None,
        _ => Literal::Other,
    }
}

/// Flattens `identifier` / `attribute` / `dotted_name` chains to a dotted
/// string. Returns `None` for anything else, so an unresolvable callee is
/// never silently rendered as a partial path.
///
/// An attribute chain is a linear left-spine (`attribute(attribute(id, b), c)`
/// for `a.b.c`), so this descends `object` in a loop. Recursing here was a third
/// unbounded-depth path into the stack limit.
fn dotted_text(node: Node, src: &[u8]) -> Option<String> {
    let mut segments: Vec<String> = Vec::new();
    let mut current = node;
    loop {
        match current.kind() {
            "identifier" | "dotted_name" => {
                segments.push(node_text(current, src)?.replace(char::is_whitespace, ""));
                break;
            }
            "attribute" => {
                segments.push(node_text(current.child_by_field_name("attribute")?, src)?);
                current = current.child_by_field_name("object")?;
            }
            _ => return None,
        }
    }
    segments.reverse();
    Some(segments.join("."))
}

/// The text between a string's quotes. Concatenates every `string_content`
/// child so an f-string's literal segments still contribute, and returns
/// `Some("")` for an empty string rather than `None`.
fn string_content(node: Node, src: &[u8]) -> Option<String> {
    let mut cursor = node.walk();
    let mut parts = String::new();
    for child in node.children(&mut cursor) {
        if child.kind() == "string_content"
            && let Some(t) = node_text(child, src)
        {
            parts.push_str(&t);
        }
    }
    Some(parts)
}

fn node_text(node: Node, src: &[u8]) -> Option<String> {
    node.utf8_text(src).ok().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> PyFile {
        parse_python("main.py", src).expect("parser constructs")
    }

    fn values(facts: &[Fact<String>]) -> Vec<&str> {
        facts.iter().map(|f| f.value.as_str()).collect()
    }

    fn bindings(f: &PyFile) -> Vec<(&str, &Literal)> {
        f.assignments
            .iter()
            .map(|a| (a.name.as_str(), &a.value))
            .collect()
    }

    #[test]
    fn resolves_dotted_call_paths() {
        let f = parse("uvicorn.run(app, host=\"0.0.0.0\", port=8000)\n");
        assert_eq!(f.calls.len(), 1);
        assert_eq!(f.calls[0].callee, "uvicorn.run");
        assert_eq!(f.calls[0].callee_tail(), "run");
        assert_eq!(f.calls[0].kwarg("port"), Some(&Literal::Int(8000)));
        assert_eq!(
            f.calls[0].kwarg("host").and_then(Literal::as_str),
            Some("0.0.0.0")
        );
    }

    #[test]
    fn an_env_var_with_a_numeric_default_is_read() {
        let env = |name: &str, default| Literal::EnvDefault {
            var: name.into(),
            default,
        };
        let f = parse(
            "uvicorn.run(app, port=int(os.getenv(\"APP_PORT\", \"5000\")))\n\
             port = os.environ.get(\"WEB_PORT\") or 7000\n\
             p = int(os.getenv(\"X\", default=6000))\n\
             q = os.getenv(\"A\", os.getenv(\"B\", \"1\"))\n",
        );
        assert_eq!(f.calls[0].kwarg("port"), Some(&env("APP_PORT", 5000)));
        let values: Vec<&Literal> = f.assignments.iter().map(|a| &a.value).collect();
        assert_eq!(
            values,
            [&env("WEB_PORT", 7000), &env("X", 6000), &Literal::Other]
        );
    }

    #[test]
    fn a_non_literal_kwarg_is_other_not_a_guessed_value() {
        let f = parse("uvicorn.run(app, port=port)\n");
        assert_eq!(f.calls[0].kwarg("port"), Some(&Literal::Other));
        let g = parse("uvicorn.run(app, port=int(os.getenv(\"PORT\", \"8000\")))\n");
        assert_eq!(
            g.calls[0].kwarg("port"),
            Some(&Literal::EnvDefault {
                var: "PORT".into(),
                default: 8000
            })
        );
    }

    #[test]
    fn collects_plain_and_from_imports() {
        let f = parse(
            "import opentelemetry.sdk.trace\n\
             from a2a.types import AgentCard, AgentSkill\n\
             import structlog as slog\n",
        );
        assert!(f.imports.contains(&"opentelemetry.sdk.trace".to_string()));
        assert!(f.imports.contains(&"a2a.types".to_string()));
        assert!(f.imports.contains(&"structlog".to_string()));
        assert!(f.imported_names.contains(&"AgentCard".to_string()));
        assert!(f.imported_names.contains(&"AgentSkill".to_string()));
    }

    #[test]
    fn a_comment_is_not_a_call() {
        let f = parse("# TracerProvider() should be set up here\nx = 1\n");
        assert!(f.calls.is_empty());
    }

    #[test]
    fn a_docstring_is_neither_a_call_nor_a_value_string() {
        let f = parse(
            "def setup():\n\
             \x20\x20\x20\x20\"\"\"Should call TracerProvider() and bind 0.0.0.0 someday.\"\"\"\n\
             \x20\x20\x20\x20pass\n",
        );
        assert!(f.calls.is_empty(), "docstring must not register a call");
        assert!(
            !values(&f.strings).iter().any(|s| s.contains("0.0.0.0")),
            "docstring must not register as a value string: {:?}",
            f.strings
        );
    }

    #[test]
    fn a_class_definition_is_not_a_call() {
        let f = parse("class AgentCard(BaseModel):\n    name: str\n");
        assert!(!f.calls.iter().any(|c| c.callee == "AgentCard"));
    }

    #[test]
    fn formatting_does_not_change_extraction() {
        let one_line = parse("click.option(\"--port\", \"port\", default=5000)\n");
        let multi_line = parse(
            "click.option(\n\
             \x20\x20\x20\x20\"--port\",\n\
             \x20\x20\x20\x20\"port\",\n\
             \x20\x20\x20\x20default=5000,\n\
             )\n",
        );
        assert_eq!(one_line.calls[0].callee, multi_line.calls[0].callee);
        assert_eq!(
            one_line.calls[0].kwarg("default"),
            multi_line.calls[0].kwarg("default")
        );
        assert_eq!(
            multi_line.calls[0].kwarg("default"),
            Some(&Literal::Int(5000))
        );
    }

    #[test]
    fn decorated_call_is_collected() {
        let f = parse(
            "@click.option(\"--port\", default=5000)\n\
             def main(port):\n\
             \x20\x20\x20\x20pass\n",
        );
        let c = f
            .calls
            .iter()
            .find(|c| c.callee == "click.option")
            .expect("decorator call collected");
        assert_eq!(c.kwarg("default"), Some(&Literal::Int(5000)));
        assert_eq!(c.positional[0].as_str(), Some("--port"));
    }

    #[test]
    fn collects_env_reads_via_call_and_subscript() {
        let f = parse(
            "import os\n\
             a = os.getenv(\"HOST_OVERRIDE\")\n\
             b = os.environ[\"SECRET_TOKEN\"]\n\
             c = os.environ.get(\"CUSTOM_API_KEY\")\n",
        );
        let call_keys: Vec<_> = f
            .calls
            .iter()
            .filter(|c| matches!(c.callee_tail(), "getenv" | "get"))
            .filter_map(|c| c.positional.first().and_then(Literal::as_str))
            .collect();
        assert!(call_keys.contains(&"HOST_OVERRIDE"));
        assert!(call_keys.contains(&"CUSTOM_API_KEY"));
        assert_eq!(values(&f.env_subscripts), ["SECRET_TOKEN"]);
    }

    #[test]
    fn collects_assignments_of_literals() {
        let f = parse("host = \"0.0.0.0\"\nport = 9091\nother = compute()\n");
        assert_eq!(
            bindings(&f),
            [
                ("host", &Literal::Str("0.0.0.0".into())),
                ("port", &Literal::Int(9091)),
                ("other", &Literal::Other),
            ]
        );
    }

    #[test]
    fn broken_source_still_yields_partial_facts_and_flags_the_parse() {
        let f = parse("import structlog\ndef broken(:\n    uvicorn.run(app, port=8000)\n");
        assert!(!f.parse_ok, "error nodes must be reported");
        assert!(
            f.imports.contains(&"structlog".to_string()),
            "partial tree should still carry what parsed"
        );
    }

    #[test]
    fn value_strings_are_collected_but_bare_statements_are_not() {
        let f = parse("\"module docstring\"\nhost = \"0.0.0.0\"\n");
        assert_eq!(values(&f.strings), ["0.0.0.0"]);
    }

    #[test]
    fn records_the_local_alias_for_an_aliased_import() {
        let f = parse("from a2a.types import AgentCard as Card\n");
        assert!(
            f.import_aliases
                .contains(&("AgentCard".to_string(), "Card".to_string()))
        );
        // The original name is still recorded, so "was it imported at all"
        // stays answerable.
        assert!(f.imported_names.contains(&"AgentCard".to_string()));
    }

    #[test]
    fn an_unaliased_import_records_the_name_as_its_own_local() {
        let f = parse("from a2a.types import AgentCard\n");
        assert!(
            f.import_aliases
                .contains(&("AgentCard".to_string(), "AgentCard".to_string()))
        );
    }

    #[test]
    fn detects_a_kwargs_splat_on_a_call() {
        let f = parse("uvicorn.run(app, **CONFIG)\n");
        assert!(f.calls[0].has_splat);
        let g = parse("uvicorn.run(app, port=8000)\n");
        assert!(!g.calls[0].has_splat);
    }

    #[test]
    fn a_quoted_number_reads_as_an_integer_leniently_but_not_strictly() {
        let f = parse("click.option(\"--port\", default=\"5000\")\n");
        let v = f.calls[0].kwarg("default").unwrap();
        assert_eq!(v.as_int(), None, "strict read must stay None");
        assert_eq!(v.as_int_lenient(), Some(5000));
    }

    #[test]
    fn a_non_numeric_string_is_not_an_integer_even_leniently() {
        let f = parse("click.option(\"--port\", default=\"auto\")\n");
        assert_eq!(f.calls[0].kwarg("default").unwrap().as_int_lenient(), None);
    }

    /// Regression for a confirmed remote crash: nesting depth in uploaded
    /// source is attacker-chosen, and the recursive walk aborted the *process*
    /// (`SIGABRT`, uncatchable) at ~2000 nested parens / ~1000 nested calls on
    /// tokio's 2 MiB blocking stack — where the server runs `analyze`. Depths
    /// here are well past every measured limit; the assertion is simply that
    /// the call returns.
    #[test]
    fn deeply_nested_expressions_do_not_exhaust_the_stack() {
        // Well past every measured limit (~2000 parens / ~1000 calls).
        const DEPTH: usize = 8_000;
        {
            let depth = DEPTH;
            let parens = format!("x = {}1{}\n", "(".repeat(depth), ")".repeat(depth));
            assert!(
                parse_python("main.py", &parens).is_some(),
                "parens at depth {depth}"
            );

            let calls = format!("x = {}1{}\n", "f(".repeat(depth), ")".repeat(depth));
            assert!(
                parse_python("main.py", &calls).is_some(),
                "calls at depth {depth}"
            );

            let chain = format!("x = \"a\"{}\n", " + \"a\"".repeat(depth));
            assert!(
                parse_python("main.py", &chain).is_some(),
                "binop chain at depth {depth}"
            );

            let attrs = format!("x = a{}.run()\n", ".b".repeat(depth));
            assert!(
                parse_python("main.py", &attrs).is_some(),
                "attribute chain at {depth}"
            );

            let unary = format!("x = {}5\n", "-".repeat(depth));
            assert!(
                parse_python("main.py", &unary).is_some(),
                "unary stack at depth {depth}"
            );
        }
    }

    /// The iterative walk must reproduce the recursive one's pre-order, because
    /// collectors act on the first matching call they find.
    #[test]
    fn traversal_visits_calls_in_source_order() {
        let f = parse("first()\nsecond()\nthird()\n");
        let order: Vec<&str> = f.calls.iter().map(|c| c.callee.as_str()).collect();
        assert_eq!(order, vec!["first", "second", "third"]);
    }

    #[test]
    fn a_long_attribute_chain_still_resolves_to_a_dotted_callee() {
        let f = parse("a.b.c.d.run(port=5000)\n");
        assert_eq!(f.calls[0].callee, "a.b.c.d.run");
        assert_eq!(f.calls[0].callee_tail(), "run");
    }

    #[test]
    fn a_negative_integer_literal_keeps_its_sign() {
        let f = parse("x = f(-5000)\ny = f(--5000)\n");
        assert_eq!(f.calls[0].positional[0], Literal::Int(-5000));
        assert_eq!(f.calls[1].positional[0], Literal::Int(5000));
    }

    /// Each item knows where it is, for the finding that points at it.
    #[test]
    fn items_carry_their_location() {
        let f = parse("import os\nuvicorn.run(app, port=5000)\nhost = \"127.0.0.1\"\n");
        assert_eq!(f.calls[0].at.line, 2);
        assert_eq!(f.calls[0].at.snippet, "uvicorn.run(app, port=5000)");
        let host = &f.strings[0];
        assert_eq!((host.value.as_str(), host.at.line), ("127.0.0.1", 3));
        assert_eq!(f.assignments[0].at.file, "main.py");
    }

    #[test]
    fn module_containers_and_function_writes_are_collected() {
        let f = parse(
            "SESSIONS = {}\n\
             history = []\n\
             cache = defaultdict(list)\n\
             LIMIT = 5\n\
             def handle(user, msg):\n\
             \x20\x20\x20\x20SESSIONS[user] = msg\n\
             \x20\x20\x20\x20history.append(msg)\n\
             \x20\x20\x20\x20local = {}\n\
             \x20\x20\x20\x20local[user] = 1\n",
        );
        assert_eq!(
            values(&f.module_containers),
            ["SESSIONS", "history", "cache"]
        );
        assert_eq!(values(&f.function_writes), ["SESSIONS", "history", "local"]);
        assert_eq!(f.function_writes[0].at.line, 6);
    }

    /// Writes at import time (module level, a class body) are setup, not
    /// per-request state.
    #[test]
    fn writes_outside_functions_are_not_function_writes() {
        let f = parse("REG = {}\nREG[\"a\"] = 1\nclass C:\n    REG.update(b=2)\n");
        assert!(f.function_writes.is_empty(), "{:?}", f.function_writes);
    }
}
