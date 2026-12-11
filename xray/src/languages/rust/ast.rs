//! Rust source read from a real parse tree, for the same reason as the other
//! readers (`../python/ast.rs`): a comment, a doc comment or an attribute is
//! a different node kind from a call or a value, so text that only looks like
//! code never reads as code.
//!
//! Macro arguments are token trees, not expressions: a call inside `vec![...]`
//! is not seen as a call. Their string literals still are strings, which is
//! what `format!("0.0.0.0:{port}")` needs.

use std::collections::HashSet;

use tree_sitter::{Node, Parser};

use crate::facts::{Fact, locate};
use crate::schema::Location;

/// A value in an argument, a struct field or a binding. Anything this parse
/// does not evaluate is `Other`, never a guessed value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Int(i64),
    Str(String),
    /// A path or a name: `addr`, `Ipv4Addr::LOCALHOST`, `std::io::stdout`.
    Path(String),
    /// `(a, b)`, one level deep.
    Tuple(Vec<Literal>),
    /// `[127, 0, 0, 1]`, one level deep.
    Array(Vec<Literal>),
    /// `format!("...", ...)`, by its format string.
    Format(String),
    /// A call, by its callee: `std::io::stdout()`.
    Call(String),
    /// An env var with a literal to fall back to:
    /// `std::env::var("APP_PORT").ok().and_then(..).unwrap_or(5000)`.
    EnvDefault {
        var: String,
        default: String,
    },
    Other,
}

impl Literal {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Literal::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Literal::Int(n) => Some(*n),
            _ => None,
        }
    }
}

/// One call site, with its callee as written: `reqwest::Client::new`,
/// `client.post`, `tracing_subscriber::fmt().with_writer`.
#[derive(Debug, Clone)]
pub struct CallInfo {
    pub callee: String,
    pub positional: Vec<Literal>,
    pub at: Location,
}

impl CallInfo {
    /// The last segment: `new` for `reqwest::Client::new`.
    pub fn callee_tail(&self) -> &str {
        self.callee
            .rsplit(['.', ':'])
            .next()
            .unwrap_or(&self.callee)
    }

    /// The first segment: `reqwest` for `reqwest::Client::new`.
    pub fn callee_root(&self) -> &str {
        self.callee.split(['.', ':']).next().unwrap_or(&self.callee)
    }
}

/// A struct expression, by its type: `AgentCard { name: ..., skills: ... }`.
#[derive(Debug, Clone)]
pub struct Composite {
    pub type_name: String,
    pub at: Location,
}

impl Composite {
    pub fn type_tail(&self) -> &str {
        self.type_name.rsplit(':').next().unwrap_or(&self.type_name)
    }
}

/// A name brought in by `use`: `use async_openai::Client as Oai;` binds `Oai`
/// to `async_openai::Client`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Use {
    pub path: String,
    pub local: String,
}

/// A `let`, `const` or `static` binding of one name.
#[derive(Debug, Clone)]
pub struct Binding {
    pub name: String,
    pub value: Literal,
    pub at: Location,
}

/// A read of one environment variable.
#[derive(Debug, Clone)]
pub struct EnvRead {
    pub name: String,
    /// The program fails when it is unset: `.unwrap()`, `.expect(..)` or `?`
    /// on the result, possibly after `map_err` and the like.
    pub required: bool,
    pub at: Location,
}

/// A clap flag declared on a struct field: `#[arg(long, default_value_t =
/// 5001)] port: u16`.
#[derive(Debug, Clone)]
pub struct FlagField {
    /// The flag as typed: the field name with `_` as `-`.
    pub name: String,
    pub default: Literal,
    pub at: Location,
}

/// What one parsed `.rs` file holds.
#[derive(Debug, Default)]
pub struct RsFile {
    /// Relative to the agent root.
    pub path: String,
    pub uses: Vec<Use>,
    pub calls: Vec<CallInfo>,
    pub composites: Vec<Composite>,
    /// String literals used as values. Strings in attributes and in
    /// compile-time macros (`env!`, `include_str!`) are never here.
    pub strings: Vec<Fact<String>>,
    pub bindings: Vec<Binding>,
    pub env_reads: Vec<EnvRead>,
    /// String fallbacks of env reads: `.unwrap_or_else(|_| "d".into())`.
    pub env_defaults: Vec<String>,
    pub flag_fields: Vec<FlagField>,
    /// `static` items holding a collection: shared by every request.
    pub static_containers: Vec<Fact<String>>,
    /// Writes, inside a function, into a collection reached from a bare
    /// name: `SESSIONS.lock().unwrap().insert(k, v)`.
    pub function_writes: Vec<Fact<String>>,
    /// Calls to a `tracing_subscriber` formatter that are given a writer
    /// (`fmt().with_writer(w)`): they do not write to stdout.
    pub redirected_formatters: HashSet<usize>,
    /// The call node of every call in `calls`, by index, for
    /// `redirected_formatters`.
    pub call_nodes: Vec<usize>,
    /// False when the parse tree contains error nodes.
    pub parse_ok: bool,
}

/// Parses one Rust file. `None` only when the parser cannot be built; a file
/// with syntax errors still yields what its partial tree holds.
pub fn parse_rust(path: &str, source: &str) -> Option<RsFile> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    let mut out = RsFile {
        path: path.to_string(),
        parse_ok: !root.has_error(),
        ..Default::default()
    };
    let mut walk = Walk {
        src: Src { path, text: source },
        out: &mut out,
        required: HashSet::new(),
    };
    walk.run(root);
    Some(out)
}

struct Src<'a> {
    path: &'a str,
    text: &'a str,
}

impl Src<'_> {
    fn at(&self, node: Node) -> Location {
        locate(self.path, self.text, node.start_byte(), node.end_byte())
    }

    fn text(&self, node: Node) -> Option<String> {
        node.utf8_text(self.text.as_bytes()).ok().map(str::to_owned)
    }
}

/// Where a node is: whether it runs per call, and whether its strings are
/// values the program uses.
#[derive(Debug, Clone, Copy)]
struct Place {
    in_function: bool,
    values: bool,
}

const FUNCTION_KINDS: &[&str] = &["function_item", "closure_expression"];

/// Attributes that mark the item after them as test code.
const TEST_ATTRIBUTES: &[&str] = &["#[cfg(test)]", "#[test]"];

/// Macros whose strings are read at compile time, never at runtime.
const COMPILE_TIME_MACROS: &[&str] = &[
    "env",
    "option_env",
    "include_str",
    "include_bytes",
    "include",
];

/// Calls that read one env var by name.
const ENV_READ_CALLS: &[&str] = &[
    "env::var",
    "env::var_os",
    "std::env::var",
    "std::env::var_os",
];

/// Methods that turn an unset variable into a panic or an error returned.
const FAILING_METHODS: &[&str] = &["unwrap", "expect"];

/// Methods that carry a missing variable through to the next one unchanged.
const CARRYING_METHODS: &[&str] = &[
    "map_err",
    "context",
    "with_context",
    "map",
    "and_then",
    "as_deref",
    "as_ref",
    "ok",
    "ok_or",
    "ok_or_else",
];

/// Methods that supply a value when the variable is unset.
const FALLBACK_METHODS: &[&str] = &["unwrap_or", "unwrap_or_else", "map_or", "map_or_else"];

/// Collection types a `static` holds shared state in.
const COLLECTION_TYPES: &[&str] = &[
    "HashMap", "BTreeMap", "HashSet", "BTreeSet", "Vec", "VecDeque", "DashMap",
];

/// Methods that change a collection.
const MUTATING_METHODS: &[&str] = &[
    "insert",
    "push",
    "push_back",
    "push_front",
    "extend",
    "entry",
    "remove",
    "clear",
    "retain",
    "append",
];

/// A string search inside a fallback's argument looks at most this many
/// nodes: `|_| "https://...".into()` needs a handful.
const FALLBACK_SEARCH_LIMIT: usize = 32;

struct Walk<'a, 'f> {
    src: Src<'a>,
    out: &'f mut RsFile,
    /// Env-read calls whose result is unwrapped, expected or `?`-ed.
    required: HashSet<usize>,
}

impl Walk<'_, '_> {
    /// Pre-order over an explicit worklist, never recursion: nesting depth in
    /// uploaded source is chosen by its author (see `walk_tree` in
    /// `../python/ast.rs`). Children are pushed reversed, so they are visited
    /// in reading order.
    fn run(&mut self, root: Node) {
        let mut pending = vec![(
            root,
            Place {
                in_function: false,
                values: true,
            },
        )];
        let mut children: Vec<Node> = Vec::new();
        while let Some((node, place)) = pending.pop() {
            self.visit(node, place);
            let kind = node.kind();
            let child_place = Place {
                in_function: place.in_function || FUNCTION_KINDS.contains(&kind),
                values: place.values
                    && kind != "attribute_item"
                    && !self.is_compile_time_macro(node),
            };
            children.clear();
            let mut cursor = node.walk();
            let mut skip_next_item = false;
            for child in node.named_children(&mut cursor) {
                if child.kind() == "attribute_item" {
                    skip_next_item |= self.marks_test_code(child);
                    children.push(child);
                } else if std::mem::take(&mut skip_next_item) {
                    // Test code is not the agent: a test binding
                    // `127.0.0.1:0` must not read as the agent's listener.
                } else {
                    children.push(child);
                }
            }
            pending.extend(children.iter().rev().map(|child| (*child, child_place)));
        }
    }

    /// `#[cfg(test)]`, `#[test]`, `#[tokio::test]` and the like.
    fn marks_test_code(&self, attribute: Node) -> bool {
        self.src.text(attribute).is_some_and(|text| {
            let inner: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            TEST_ATTRIBUTES.contains(&inner.as_str()) || inner.ends_with("::test]")
        })
    }

    fn is_compile_time_macro(&self, node: Node) -> bool {
        node.kind() == "macro_invocation"
            && macro_name(node, &self.src)
                .is_some_and(|m| COMPILE_TIME_MACROS.contains(&m.as_str()))
    }

    fn visit(&mut self, node: Node, place: Place) {
        match node.kind() {
            "use_declaration" => self.use_declaration(node),
            "call_expression" => {
                self.call(node);
                if place.in_function {
                    self.mutating_call(node);
                }
            }
            "try_expression" => {
                if let Some(inner) = node.named_child(0) {
                    self.mark_required(inner);
                }
            }
            "struct_expression" => self.composite(node),
            "let_declaration" => self.binding(node, "pattern"),
            "const_item" => self.binding(node, "name"),
            "static_item" => {
                self.binding(node, "name");
                self.static_container(node);
            }
            "field_declaration_list" => self.flag_fields(node),
            "string_literal" | "raw_string_literal" if place.values => {
                if let Some(value) = string_value(node, &self.src) {
                    self.out.strings.push(Fact {
                        value,
                        at: self.src.at(node),
                    });
                }
            }
            _ => {}
        }
    }

    /// `use a::b::C;`, `use a::{b, c::D as E};`, `use a::*;`. Use trees nest,
    /// so they are walked with a worklist too.
    fn use_declaration(&mut self, node: Node) {
        let Some(argument) = node.child_by_field_name("argument") else {
            return;
        };
        let mut pending = vec![(argument, String::new())];
        while let Some((tree, prefix)) = pending.pop() {
            let join = |rest: &str| {
                if prefix.is_empty() {
                    rest.to_string()
                } else {
                    format!("{prefix}::{rest}")
                }
            };
            match tree.kind() {
                "identifier" | "crate" | "super" | "scoped_identifier" => {
                    let Some(text) = self.src.text(tree) else {
                        continue;
                    };
                    let path = join(&text);
                    let local = path.rsplit("::").next().unwrap_or(&path).to_string();
                    self.out.uses.push(Use { path, local });
                }
                "self" => {
                    if let Some(local) = prefix.rsplit("::").next().filter(|l| !l.is_empty()) {
                        self.out.uses.push(Use {
                            path: prefix.clone(),
                            local: local.to_string(),
                        });
                    }
                }
                "use_as_clause" => {
                    let path = tree
                        .child_by_field_name("path")
                        .and_then(|p| self.src.text(p));
                    let alias = tree
                        .child_by_field_name("alias")
                        .and_then(|a| self.src.text(a));
                    if let (Some(path), Some(local)) = (path, alias) {
                        self.out.uses.push(Use {
                            path: join(&path),
                            local,
                        });
                    }
                }
                "scoped_use_list" => {
                    let path = tree
                        .child_by_field_name("path")
                        .and_then(|p| self.src.text(p))
                        .map_or(prefix.clone(), |p| join(&p));
                    if let Some(list) = tree.child_by_field_name("list") {
                        pending.push((list, path));
                    }
                }
                "use_list" => {
                    let mut cursor = tree.walk();
                    for item in tree.named_children(&mut cursor) {
                        pending.push((item, prefix.clone()));
                    }
                }
                "use_wildcard" => {
                    if let Some(path) = tree.named_child(0).and_then(|p| self.src.text(p)) {
                        self.out.uses.push(Use {
                            path: join(&path),
                            local: "*".to_string(),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    fn call(&mut self, node: Node) {
        let Some(function) = node.child_by_field_name("function") else {
            return;
        };
        let Some(callee) = callee_text(function, &self.src) else {
            return;
        };
        let arguments: Vec<Node> = node
            .child_by_field_name("arguments")
            .map(|args| {
                let mut cursor = args.walk();
                args.named_children(&mut cursor)
                    .filter(|a| !a.kind().ends_with("comment") && a.kind() != "attribute_item")
                    .collect()
            })
            .unwrap_or_default();
        let info = CallInfo {
            positional: arguments
                .iter()
                .map(|a| literal_of(*a, &self.src, 0))
                .collect(),
            callee,
            at: self.src.at(node),
        };
        let method = info.callee_tail().to_string();
        if FAILING_METHODS.contains(&method.as_str())
            && let Some(receiver) = method_receiver(node)
        {
            self.mark_required(receiver);
        }
        if FALLBACK_METHODS.contains(&method.as_str())
            && let Some(receiver) = method_receiver(node)
            && env_read_under(receiver, &self.src).is_some()
            && let Some(default) = arguments
                .iter()
                .find_map(|a| first_string_within(*a, &self.src))
        {
            self.out.env_defaults.push(default);
        }
        if method == "with_writer"
            && let Some(receiver) = method_receiver(node)
        {
            self.out
                .redirected_formatters
                .insert(transparent(receiver).id());
        }
        if ENV_READ_CALLS.contains(&info.callee.as_str())
            && let Some(name) = info.positional.first().and_then(Literal::as_str)
        {
            self.out.env_reads.push(EnvRead {
                name: name.to_string(),
                required: self.required.contains(&node.id()),
                at: info.at.clone(),
            });
        }
        self.out.call_nodes.push(node.id());
        self.out.calls.push(info);
    }

    /// `node` is unwrapped, expected or `?`-ed: if it carries an env read, the
    /// read is required.
    fn mark_required(&mut self, node: Node) {
        if let Some(read) = env_read_under(node, &self.src) {
            self.required.insert(read.id());
        }
    }

    fn composite(&mut self, node: Node) {
        let Some(type_name) = node
            .child_by_field_name("name")
            .and_then(|n| self.src.text(n))
        else {
            return;
        };
        self.out.composites.push(Composite {
            type_name: type_name.split_whitespace().collect(),
            at: self.src.at(node),
        });
    }

    /// `let name = value;`, `const NAME: T = value;`, `static NAME: T = value;`.
    fn binding(&mut self, node: Node, name_field: &str) {
        let Some(name) = node.child_by_field_name(name_field) else {
            return;
        };
        if name.kind() != "identifier" {
            return;
        }
        let Some(name) = self.src.text(name) else {
            return;
        };
        let value = node
            .child_by_field_name("value")
            .map_or(Literal::Other, |v| literal_of(v, &self.src, 0));
        self.out.bindings.push(Binding {
            name,
            value,
            at: self.src.at(node),
        });
    }

    fn static_container(&mut self, node: Node) {
        let holds_collection = node
            .child_by_field_name("type")
            .and_then(|t| self.src.text(t))
            .is_some_and(|t| COLLECTION_TYPES.iter().any(|c| mentions_type(&t, c)));
        if holds_collection
            && let Some(name) = node
                .child_by_field_name("name")
                .and_then(|n| self.src.text(n))
        {
            self.out.static_containers.push(Fact {
                value: name,
                at: self.src.at(node),
            });
        }
    }

    /// clap fields: each attribute before a field applies to it.
    fn flag_fields(&mut self, list: Node) {
        let mut attributes: Vec<String> = Vec::new();
        let mut cursor = list.walk();
        for child in list.named_children(&mut cursor) {
            match child.kind() {
                "attribute_item" => {
                    if let Some(text) = self.src.text(child) {
                        attributes.push(text);
                    }
                }
                "field_declaration" => {
                    let default = attributes.iter().find_map(|a| clap_default(a));
                    let name = child
                        .child_by_field_name("name")
                        .and_then(|n| self.src.text(n));
                    if let (Some(default), Some(name)) = (default, name) {
                        self.out.flag_fields.push(FlagField {
                            name: name.replace('_', "-"),
                            default,
                            at: self.src.at(child),
                        });
                    }
                    attributes.clear();
                }
                _ => {}
            }
        }
    }

    /// `NAME.lock().unwrap().insert(k, v)` and the like, on a bare name.
    fn mutating_call(&mut self, node: Node) {
        let Some(function) = node.child_by_field_name("function") else {
            return;
        };
        if function.kind() != "field_expression" {
            return;
        }
        let mutates = function
            .child_by_field_name("field")
            .and_then(|f| self.src.text(f))
            .is_some_and(|m| MUTATING_METHODS.contains(&m.as_str()));
        if !mutates {
            return;
        }
        if let Some(root) = function
            .child_by_field_name("value")
            .and_then(receiver_root)
            && root.kind() == "identifier"
            && let Some(name) = self.src.text(root)
        {
            self.out.function_writes.push(Fact {
                value: name,
                at: self.src.at(node),
            });
        }
    }
}

/// Is `t`'s text naming `ty` as a whole word: `Mutex<HashMap<..>>` names
/// `HashMap`, `MyHashMapLike` does not.
fn mentions_type(t: &str, ty: &str) -> bool {
    t.match_indices(ty).any(|(i, _)| {
        let before = t[..i].chars().next_back();
        let after = t[i + ty.len()..].chars().next();
        !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
            && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

/// The default a clap attribute gives its field: `default_value_t = 5001` or
/// `default_value = "5001"`.
fn clap_default(attribute: &str) -> Option<Literal> {
    for key in ["default_value_t", "default_value"] {
        let Some(at) = attribute.find(key) else {
            continue;
        };
        let rest = attribute[at + key.len()..].trim_start();
        let Some(value) = rest.strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        let token: String = value
            .chars()
            .take_while(|c| !matches!(c, ',' | ')' | ']'))
            .collect();
        let token = token.trim();
        if let Some(quoted) = token.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
            return Some(Literal::Str(quoted.to_string()));
        }
        return Some(int_value(token).map(Literal::Int).unwrap_or(Literal::Other));
    }
    None
}

/// The receiver of a method call: `x` in `x.unwrap()`.
fn method_receiver(call: Node) -> Option<Node> {
    let function = call.child_by_field_name("function")?;
    (function.kind() == "field_expression")
        .then(|| function.child_by_field_name("value"))
        .flatten()
}

/// The env-read call `node` carries, through methods that keep a missing
/// variable missing: `env::var("X").map_err(..)` carries `env::var("X")`.
fn env_read_under<'t>(node: Node<'t>, src: &Src) -> Option<Node<'t>> {
    let mut current = transparent(node);
    loop {
        if current.kind() != "call_expression" {
            return None;
        }
        let function = current.child_by_field_name("function")?;
        if function.kind() == "field_expression" {
            let method = src.text(function.child_by_field_name("field")?)?;
            if !CARRYING_METHODS.contains(&method.as_str()) {
                return None;
            }
            current = transparent(function.child_by_field_name("value")?);
        } else {
            let callee = callee_text(function, src)?;
            return ENV_READ_CALLS.contains(&callee.as_str()).then_some(current);
        }
    }
}

/// The name a chain of method calls, `.await`, `?`, field reads and derefs
/// starts from: `SESSIONS` in `SESSIONS.lock().await.entry(k)`.
fn receiver_root(node: Node) -> Option<Node> {
    let mut current = node;
    loop {
        current = match current.kind() {
            "identifier" | "scoped_identifier" => return Some(current),
            "call_expression" => {
                let function = current.child_by_field_name("function")?;
                if function.kind() != "field_expression" {
                    return None;
                }
                function.child_by_field_name("value")?
            }
            "field_expression" => current.child_by_field_name("value")?,
            "await_expression"
            | "try_expression"
            | "parenthesized_expression"
            | "unary_expression" => current.named_child(0)?,
            "reference_expression" => current.child_by_field_name("value")?,
            _ => return None,
        };
    }
}

/// The first string literal inside `node`.
fn first_string_within(node: Node, src: &Src) -> Option<String> {
    first_within(node, src, |n, s| {
        matches!(n.kind(), "string_literal" | "raw_string_literal")
            .then(|| string_value(n, s))
            .flatten()
    })
}

/// The first string or integer literal inside `node`, as text.
fn first_value_within(node: Node, src: &Src) -> Option<String> {
    first_within(node, src, |n, s| match n.kind() {
        "string_literal" | "raw_string_literal" => string_value(n, s),
        "integer_literal" => s.text(n).and_then(|t| int_value(&t)).map(|v| v.to_string()),
        _ => None,
    })
}

/// The first node inside `node` that `accept` takes, in reading order,
/// looking at no more than `FALLBACK_SEARCH_LIMIT` nodes.
fn first_within(
    node: Node,
    src: &Src,
    accept: impl Fn(Node, &Src) -> Option<String>,
) -> Option<String> {
    let mut pending = vec![node];
    let mut seen = 0;
    while let Some(current) = pending.pop() {
        seen += 1;
        if seen > FALLBACK_SEARCH_LIMIT {
            return None;
        }
        if let Some(value) = accept(current, src) {
            return Some(value);
        }
        // `env!("CARGO_PKG_NAME")` names a build-time variable, not a value.
        if current.kind() == "macro_invocation"
            && macro_name(current, src).is_some_and(|m| COMPILE_TIME_MACROS.contains(&m.as_str()))
        {
            continue;
        }
        let mut cursor = current.walk();
        let children: Vec<Node> = current.named_children(&mut cursor).collect();
        pending.extend(children.into_iter().rev());
    }
    None
}

/// The node inside parentheses and references.
fn transparent(node: Node) -> Node {
    let mut current = node;
    loop {
        current = match current.kind() {
            "parenthesized_expression" => match current.named_child(0) {
                Some(inner) => inner,
                None => return current,
            },
            "reference_expression" => match current.child_by_field_name("value") {
                Some(inner) => inner,
                None => return current,
            },
            _ => return current,
        };
    }
}

fn macro_name(node: Node, src: &Src) -> Option<String> {
    let name = src.text(node.child_by_field_name("macro")?)?;
    Some(name.rsplit("::").next().unwrap_or(&name).to_string())
}

/// `5000`, `5_000`, `5000u16`. A hex, octal or binary literal is not read.
fn int_value(text: &str) -> Option<i64> {
    let cleaned = text.replace('_', "");
    let split = cleaned
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(cleaned.len());
    let (digits, suffix) = cleaned.split_at(split);
    let suffix_ok = suffix.is_empty() || suffix.starts_with(['u', 'i']);
    if digits.is_empty() || !suffix_ok {
        return None;
    }
    digits.parse().ok()
}

const MAX_LITERAL_DEPTH: usize = 2;

fn literal_of(node: Node, src: &Src, depth: usize) -> Literal {
    let node = transparent(node);
    match node.kind() {
        "integer_literal" => src
            .text(node)
            .and_then(|t| int_value(&t))
            .map_or(Literal::Other, Literal::Int),
        "string_literal" | "raw_string_literal" => {
            string_value(node, src).map_or(Literal::Other, Literal::Str)
        }
        "identifier" | "scoped_identifier" => src.text(node).map_or(Literal::Other, Literal::Path),
        "tuple_expression" | "array_expression" if depth < MAX_LITERAL_DEPTH => {
            let mut cursor = node.walk();
            let items: Vec<Literal> = node
                .named_children(&mut cursor)
                .filter(|c| !c.kind().ends_with("comment") && c.kind() != "attribute_item")
                .map(|c| literal_of(c, src, depth + 1))
                .collect();
            if node.kind() == "tuple_expression" {
                Literal::Tuple(items)
            } else {
                Literal::Array(items)
            }
        }
        "macro_invocation" => {
            let is_format = macro_name(node, src).is_some_and(|m| m == "format");
            let format = node
                .named_children(&mut node.walk())
                .find(|c| c.kind() == "token_tree")
                .and_then(|tree| {
                    let mut cursor = tree.walk();
                    tree.named_children(&mut cursor)
                        .find(|c| c.kind() == "string_literal")
                        .and_then(|s| string_value(s, src))
                });
            match format {
                Some(format) if is_format => Literal::Format(format),
                _ => Literal::Other,
            }
        }
        "call_expression" => env_default(node, src).unwrap_or_else(|| {
            node.child_by_field_name("function")
                .and_then(|f| callee_text(f, src))
                .map_or(Literal::Other, Literal::Call)
        }),
        _ => Literal::Other,
    }
}

/// `env::var("X").unwrap_or(..)` and the other fallback methods, through
/// methods that keep a missing variable missing: the env var and the first
/// literal in the fallback.
fn env_default(call: Node, src: &Src) -> Option<Literal> {
    let function = call.child_by_field_name("function")?;
    if function.kind() != "field_expression" {
        return None;
    }
    let method = src.text(function.child_by_field_name("field")?)?;
    if !FALLBACK_METHODS.contains(&method.as_str()) {
        return None;
    }
    let read = env_read_under(function.child_by_field_name("value")?, src)?;
    let var = first_string_within(read.child_by_field_name("arguments")?, src)?;
    let default = first_value_within(call.child_by_field_name("arguments")?, src)?;
    Some(Literal::EnvDefault { var, default })
}

/// The text of a string literal: escapes decoded, a raw string as written.
fn string_value(node: Node, src: &Src) -> Option<String> {
    let mut cursor = node.walk();
    let mut text = String::new();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "string_content" => text.push_str(&src.text(child)?),
            "escape_sequence" => text.push_str(&unescape(&src.text(child)?)),
            _ => {}
        }
    }
    Some(text)
}

fn unescape(escape: &str) -> String {
    match escape {
        "\\n" => "\n".into(),
        "\\t" => "\t".into(),
        "\\\"" => "\"".into(),
        "\\\\" => "\\".into(),
        other => other.to_string(),
    }
}

/// A callee as written, without type arguments: paths keep `::`, method
/// calls `.`, and a call in a chain keeps its parentheses
/// (`tracing_subscriber::fmt().with_writer`). `None` for anything else.
///
/// The chain is a left spine, so this descends it in a loop.
fn callee_text(node: Node, src: &Src) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut called = false;
    let mut current = transparent(node);
    loop {
        match current.kind() {
            "identifier" | "scoped_identifier" | "self" | "field_identifier" => {
                let text: String = src.text(current)?.split_whitespace().collect();
                parts.push(if called { format!("{text}()") } else { text });
                break;
            }
            "generic_function" => current = current.child_by_field_name("function")?,
            "field_expression" => {
                let field = src.text(current.child_by_field_name("field")?)?;
                parts.push(if called {
                    format!(".{field}()")
                } else {
                    format!(".{field}")
                });
                called = false;
                current = transparent(current.child_by_field_name("value")?);
            }
            "call_expression" => {
                called = true;
                current = transparent(current.child_by_field_name("function")?);
            }
            "await_expression" | "try_expression" => current = current.named_child(0)?,
            _ => return None,
        }
    }
    parts.reverse();
    Some(parts.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> RsFile {
        parse_rust("src/main.rs", source).expect("parser builds")
    }

    fn values(facts: &[Fact<String>]) -> Vec<&str> {
        facts.iter().map(|f| f.value.as_str()).collect()
    }

    fn reads(f: &RsFile) -> Vec<(&str, bool)> {
        f.env_reads
            .iter()
            .map(|r| (r.name.as_str(), r.required))
            .collect()
    }

    fn callees(f: &RsFile) -> Vec<&str> {
        f.calls.iter().map(|c| c.callee.as_str()).collect()
    }

    #[test]
    fn callees_keep_paths_methods_and_chains() {
        let f = parse(
            "fn main() {\n    let c = reqwest::Client::new();\n    c.post(url).send();\n    tracing_subscriber::fmt().with_writer(w).init();\n}\n",
        );
        assert!(callees(&f).contains(&"reqwest::Client::new"));
        assert!(callees(&f).contains(&"c.post"));
        assert!(callees(&f).contains(&"c.post().send"));
        assert!(callees(&f).contains(&"tracing_subscriber::fmt().with_writer"));
        let new = f
            .calls
            .iter()
            .find(|c| c.callee == "reqwest::Client::new")
            .unwrap();
        assert_eq!((new.callee_root(), new.callee_tail()), ("reqwest", "new"));
        assert_eq!(new.at.line, 2);
    }

    #[test]
    fn use_trees_bind_their_names() {
        let f = parse(
            "use async_openai::{Client as Oai, types::{CreateChatCompletionRequest}};\nuse std::env;\nuse tracing_appender::rolling::{self, daily};\n",
        );
        let bound: Vec<(&str, &str)> = f
            .uses
            .iter()
            .map(|u| (u.local.as_str(), u.path.as_str()))
            .collect();
        assert!(bound.contains(&("Oai", "async_openai::Client")));
        assert!(bound.contains(&(
            "CreateChatCompletionRequest",
            "async_openai::types::CreateChatCompletionRequest"
        )));
        assert!(bound.contains(&("env", "std::env")));
        assert!(bound.contains(&("rolling", "tracing_appender::rolling")));
        assert!(bound.contains(&("daily", "tracing_appender::rolling::daily")));
    }

    #[test]
    fn comments_docs_and_attributes_are_not_values() {
        let f = parse(
            "/// Binds 127.0.0.1:5000\n// TcpListener::bind(\"127.0.0.1:1\")\n#[serde(rename = \"/data/x\")]\nstruct S;\nconst NAME: &str = env!(\"CARGO_PKG_NAME\");\n",
        );
        assert!(f.calls.is_empty());
        assert!(f.strings.is_empty(), "{:?}", f.strings);
    }

    #[test]
    fn strings_inside_format_are_values() {
        let f = parse("fn main() { let a = format!(\"0.0.0.0:{port}\"); }\n");
        assert_eq!(values(&f.strings), ["0.0.0.0:{port}"]);
        assert_eq!(
            f.bindings[0].value,
            Literal::Format("0.0.0.0:{port}".into())
        );
    }

    /// The forms the platform's Rust agents use (`oss/agents/finance-agent`).
    #[test]
    fn env_reads_know_whether_they_can_fail() {
        let f = parse(
            "fn main() -> Result<(), E> {\n\
             \x20   let base = std::env::var(\"OPENAI_BASE_URL\").unwrap_or_else(|_| \"https://api.openai.com/v1\".into());\n\
             \x20   let key = std::env::var(\"OPENAI_API_KEY\").unwrap_or_default();\n\
             \x20   if let Ok(e) = std::env::var(\"OTEL_ENDPOINT\") {}\n\
             \x20   let t = std::env::var(\"SLACK_TOKEN\").map_err(|_| \"unset\")?;\n\
             \x20   let s = env::var(\"SECRET\").expect(\"SECRET\");\n\
             \x20   let p = std::env::var(\"PORT\").ok().and_then(|p| p.parse().ok()).unwrap_or(8000);\n\
             \x20   Ok(())\n\
             }\n",
        );
        assert_eq!(
            reads(&f),
            [
                ("OPENAI_BASE_URL", false),
                ("OPENAI_API_KEY", false),
                ("OTEL_ENDPOINT", false),
                ("SLACK_TOKEN", true),
                ("SECRET", true),
                ("PORT", false),
            ]
        );
        assert_eq!(f.env_defaults, ["https://api.openai.com/v1"]);
    }

    #[test]
    fn listen_arguments_are_literals() {
        let f = parse(
            "fn main() {\n    TcpListener::bind((\"127.0.0.1\", 8080));\n    SocketAddr::from(([0, 0, 0, 0], 3000));\n    TcpListener::bind(format!(\"0.0.0.0:{port}\"));\n}\n",
        );
        assert_eq!(
            f.calls[0].positional[0],
            Literal::Tuple(vec![Literal::Str("127.0.0.1".into()), Literal::Int(8080)])
        );
        assert_eq!(
            f.calls[1].positional[0],
            Literal::Tuple(vec![
                Literal::Array(vec![
                    Literal::Int(0),
                    Literal::Int(0),
                    Literal::Int(0),
                    Literal::Int(0)
                ]),
                Literal::Int(3000)
            ])
        );
        assert_eq!(
            f.calls[2].positional[0],
            Literal::Format("0.0.0.0:{port}".into())
        );
    }

    #[test]
    fn integer_suffixes_and_separators_are_read() {
        assert_eq!(int_value("5000"), Some(5000));
        assert_eq!(int_value("5_000u16"), Some(5000));
        assert_eq!(int_value("0x1F"), None);
    }

    #[test]
    fn clap_fields_carry_their_defaults() {
        let f = parse(
            "#[derive(Parser)]\nstruct Args {\n    /// The port\n    #[arg(long, default_value_t = 5001)]\n    port: u16,\n    #[arg(long, default_value = \"127.0.0.1\")]\n    host: String,\n    verbose: bool,\n}\n",
        );
        let flags: Vec<(&str, &Literal)> = f
            .flag_fields
            .iter()
            .map(|x| (x.name.as_str(), &x.default))
            .collect();
        assert_eq!(
            flags,
            [
                ("port", &Literal::Int(5001)),
                ("host", &Literal::Str("127.0.0.1".into()))
            ]
        );
    }

    #[test]
    fn statics_holding_collections_and_their_writes_are_collected() {
        let f = parse(
            "static SESSIONS: LazyLock<Mutex<HashMap<String, Vec<String>>>> = LazyLock::new(Default::default);\n\
             static LIMIT: usize = 5;\n\
             async fn handle(id: String, m: String) {\n\
             \x20   SESSIONS.lock().unwrap().entry(id).or_default().push(m);\n\
             \x20   let mut local = Vec::new();\n\
             \x20   local.push(1);\n\
             }\n",
        );
        assert_eq!(values(&f.static_containers), ["SESSIONS"]);
        assert_eq!(
            values(&f.function_writes),
            ["SESSIONS", "SESSIONS", "local"]
        );
        assert_eq!(f.function_writes[0].at.line, 4);
    }

    #[test]
    fn a_formatter_given_a_writer_is_redirected() {
        let f = parse(
            "fn main() { tracing_subscriber::fmt().with_writer(appender).init(); tracing_subscriber::fmt().init(); }\n",
        );
        let fmt_calls: Vec<usize> = f
            .calls
            .iter()
            .zip(&f.call_nodes)
            .filter(|(c, _)| c.callee == "tracing_subscriber::fmt")
            .map(|(_, id)| *id)
            .collect();
        assert_eq!(fmt_calls.len(), 2);
        assert!(f.redirected_formatters.contains(&fmt_calls[0]));
        assert!(!f.redirected_formatters.contains(&fmt_calls[1]));
    }

    #[test]
    fn the_agent_card_struct_is_a_composite() {
        let f = parse("fn main() { let c = AgentCard { name: \"x\".into(), skills: vec![] }; }\n");
        assert_eq!(f.composites[0].type_tail(), "AgentCard");
    }

    #[test]
    fn test_code_is_not_read() {
        let f = parse(
            "fn main() { serve(); }\n\
             #[cfg(test)]\n\
             mod tests {\n\
             \x20   #[tokio::test]\n\
             \x20   async fn t() { TcpListener::bind(\"127.0.0.1:0\"); }\n\
             }\n\
             #[test]\n\
             fn u() { TcpListener::bind(\"127.0.0.1:1\"); }\n",
        );
        assert_eq!(callees(&f), ["serve"]);
        assert!(f.strings.is_empty(), "{:?}", f.strings);
    }

    #[test]
    fn broken_source_is_flagged_and_still_read() {
        let f = parse("use std::env;\nfn broken( {\n");
        assert!(!f.parse_ok);
        assert_eq!(f.uses[0].path, "std::env");
    }

    #[test]
    fn deep_nesting_does_not_exhaust_the_stack() {
        const DEPTH: usize = 8_000;
        for body in [
            format!("let x = {}1{};", "(".repeat(DEPTH), ")".repeat(DEPTH)),
            format!("let x = {}1{};", "f(".repeat(DEPTH), ")".repeat(DEPTH)),
            format!("let x = a{}.run();", ".b()".repeat(DEPTH)),
        ] {
            let source = format!("fn main() {{\n    {body}\n}}\n");
            assert!(parse_rust("src/main.rs", &source).is_some());
        }
        let nested_use = format!("use a::{}b{};\n", "{c::".repeat(DEPTH), "}".repeat(DEPTH));
        assert!(parse_rust("src/lib.rs", &nested_use).is_some());
    }
}
