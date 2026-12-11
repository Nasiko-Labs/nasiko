//! Go source read from a real parse tree, for the same reason as the other
//! readers (`../python/ast.rs`): a comment or a struct tag is a different node
//! kind from a call or a value, so text that only looks like code never reads
//! as code.

use std::collections::{HashMap, HashSet};

use tree_sitter::{Node, Parser};

use crate::facts::{Fact, locate};
use crate::schema::Location;

/// A value in an argument, a struct field or a declaration. Anything this
/// parse does not evaluate is `Other`, never a guessed value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Int(i64),
    Str(String),
    /// A name or a selector: `f`, `os.Stdout`.
    Name(String),
    /// A call, by its callee and its first string argument:
    /// `fmt.Sprintf("0.0.0.0:%d", port)` is `("fmt.Sprintf", "0.0.0.0:%d")`.
    Call {
        callee: String,
        first_str: Option<String>,
    },
    /// An env var with a literal to fall back to:
    /// `cmp.Or(os.Getenv("APP_PORT"), "5000")`.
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

    /// An integer written as one or quoted.
    pub fn as_int_lenient(&self) -> Option<i64> {
        match self {
            Literal::Int(n) => Some(*n),
            Literal::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}

/// One call site, with its callee as a dotted path (`http.ListenAndServe`).
#[derive(Debug, Clone)]
pub struct CallInfo {
    pub callee: String,
    pub positional: Vec<Literal>,
    /// The last argument is spread (`f(args...)`).
    pub has_spread: bool,
    pub at: Location,
}

impl CallInfo {
    pub fn callee_tail(&self) -> &str {
        self.callee.rsplit('.').next().unwrap_or(&self.callee)
    }

    pub fn callee_root(&self) -> &str {
        self.callee.split('.').next().unwrap_or(&self.callee)
    }

    /// The first string argument and its index.
    pub fn first_str(&self) -> Option<(usize, &str)> {
        self.positional
            .iter()
            .enumerate()
            .find_map(|(i, arg)| arg.as_str().map(|s| (i, s)))
    }
}

/// A struct literal: `http.Server{Addr: ":8000"}`, `a2a.AgentCard{...}`.
#[derive(Debug, Clone)]
pub struct Composite {
    /// The type as written, without `&` or type arguments: `http.Server`.
    pub type_name: String,
    pub fields: Vec<(String, Literal)>,
    pub at: Location,
}

impl Composite {
    pub fn type_tail(&self) -> &str {
        self.type_name.rsplit('.').next().unwrap_or(&self.type_name)
    }

    pub fn field(&self, name: &str) -> Option<&Literal> {
        self.fields.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }
}

/// An `import` line: the path, and the name it is bound to when one is given
/// (`import oai "github.com/sashabaranov/go-openai"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub path: String,
    pub alias: Option<String>,
}

/// A `name := value`, `var name = value`, `const name = value` or `name =
/// value`.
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
    /// It cannot fail on an unset variable: `os.LookupEnv`, `cmp.Or(os.Getenv(...),
    /// "d")`, or a test of the value against `""`.
    pub guarded: bool,
    /// The variable it is stored in, for `v := os.Getenv("X"); if v == "" {...}`.
    pub stored_in: Option<String>,
    pub at: Location,
}

/// What one parsed `.go` file holds.
#[derive(Debug, Default)]
pub struct GoFile {
    /// Relative to the agent root.
    pub path: String,
    pub imports: Vec<Import>,
    pub calls: Vec<CallInfo>,
    pub composites: Vec<Composite>,
    /// String literals used as values. Import paths and struct tags are never
    /// here.
    pub strings: Vec<Fact<String>>,
    /// Every binding of a name to a value, in reading order.
    pub bindings: Vec<Binding>,
    pub env_reads: Vec<EnvRead>,
    /// String fallbacks of env reads: `cmp.Or(os.Getenv("X"), "d")`.
    pub env_defaults: Vec<String>,
    /// Names compared against `""` (or whose `len` is compared to 0): a value
    /// tested for being unset.
    pub checked_for_empty: HashSet<String>,
    /// Maps and slices declared at package level, shared by every request:
    /// `var sessions = map[string]X{}`, `var store sync.Map`.
    pub package_containers: Vec<Fact<String>>,
    /// Writes, inside a function, into a container named by a bare
    /// identifier: `sessions[k] = v`, `history = append(history, m)`,
    /// `store.Store(k, v)`, `delete(sessions, k)`.
    pub function_writes: Vec<Fact<String>>,
    /// False when the parse tree contains error nodes.
    pub parse_ok: bool,
}

/// Parses one Go file. `None` only when the parser cannot be built; a file
/// with syntax errors still yields what its partial tree holds.
pub fn parse_go(path: &str, source: &str) -> Option<GoFile> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_go::LANGUAGE.into()).ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    let mut out = GoFile {
        path: path.to_string(),
        parse_ok: !root.has_error(),
        ..Default::default()
    };
    let mut walk = Walk {
        src: Src { path, text: source },
        out: &mut out,
        not_values: HashSet::new(),
        guarded: HashSet::new(),
        stored_in: HashMap::new(),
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

/// Where a statement runs: once (package level) or per call (a function).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Package,
    Function,
}

const FUNCTION_KINDS: &[&str] = &["function_declaration", "method_declaration", "func_literal"];

/// Calls that read one env var by name.
const ENV_READ_CALLS: &[&str] = &["os.Getenv", "os.LookupEnv", "syscall.Getenv"];

/// `os.LookupEnv` reports whether the variable is set: it cannot fail.
const PRESENCE_READ: &str = "os.LookupEnv";

/// `cmp.Or(a, b)` returns the first non-empty value: the env fallback of Go
/// 1.22 and later.
const FIRST_NON_EMPTY: &str = "cmp.Or";

/// Methods that change a `sync.Map`.
const MUTATING_METHODS: &[&str] = &["Store", "LoadOrStore", "Swap", "Delete", "LoadAndDelete"];

/// Package-level types that hold shared state with no initial value.
const CONTAINER_TYPES: &[&str] = &["map_type", "slice_type"];
const SYNC_MAP: &str = "sync.Map";

struct Walk<'a, 'f> {
    src: Src<'a>,
    out: &'f mut GoFile,
    /// Strings that are not values: import paths and struct tags.
    not_values: HashSet<usize>,
    /// Env reads a parent marked as unable to fail.
    guarded: HashSet<usize>,
    /// The variable each env-read call's result is stored in, by call node.
    stored_in: HashMap<usize, String>,
}

impl Walk<'_, '_> {
    /// Pre-order over an explicit worklist, never recursion: nesting depth in
    /// uploaded source is chosen by its author (see `walk_tree` in
    /// `../python/ast.rs`). Children are pushed reversed, so they are visited
    /// in reading order.
    fn run(&mut self, root: Node) {
        let mut pending = vec![(root, Scope::Package)];
        let mut children: Vec<Node> = Vec::new();
        while let Some((node, scope)) = pending.pop() {
            self.visit(node, scope);
            let child_scope = if FUNCTION_KINDS.contains(&node.kind()) {
                Scope::Function
            } else {
                scope
            };
            children.clear();
            let mut cursor = node.walk();
            children.extend(node.named_children(&mut cursor));
            pending.extend(children.iter().rev().map(|child| (*child, child_scope)));
        }
    }

    fn visit(&mut self, node: Node, scope: Scope) {
        match node.kind() {
            "import_spec" => self.import(node),
            "field_declaration" => {
                if let Some(tag) = node.child_by_field_name("tag") {
                    self.not_values.insert(tag.id());
                }
            }
            "call_expression" => {
                self.call(node);
                if scope == Scope::Function {
                    self.mutating_call(node);
                }
            }
            "composite_literal" => self.composite(node),
            "short_var_declaration" | "assignment_statement" => {
                self.bind_lists(node, "left", "right");
                if scope == Scope::Function {
                    self.function_write(node);
                }
            }
            "var_spec" | "const_spec" => {
                self.bind_lists(node, "name", "value");
                if scope == Scope::Package {
                    self.package_container(node);
                }
            }
            "inc_statement" | "dec_statement" if scope == Scope::Function => {
                if let Some(target) = node.named_child(0) {
                    self.write_into_index(node, target);
                }
            }
            "binary_expression" => self.empty_check(node),
            "interpreted_string_literal" | "raw_string_literal" => self.string(node),
            _ => {}
        }
    }

    fn import(&mut self, node: Node) {
        let Some(path_node) = node.child_by_field_name("path") else {
            return;
        };
        self.not_values.insert(path_node.id());
        let Some(path) = string_value(path_node, &self.src) else {
            return;
        };
        let alias = node
            .child_by_field_name("name")
            .filter(|n| n.kind() == "package_identifier")
            .and_then(|n| self.src.text(n));
        self.out.imports.push(Import { path, alias });
    }

    fn call(&mut self, node: Node) {
        let Some(function) = node.child_by_field_name("function") else {
            return;
        };
        let Some(callee) = dotted_text(function, &self.src) else {
            return;
        };
        let arguments: Vec<Node> = node
            .child_by_field_name("arguments")
            .map(|args| {
                let mut cursor = args.walk();
                args.named_children(&mut cursor)
                    .filter(|a| a.kind() != "comment")
                    .collect()
            })
            .unwrap_or_default();
        let mut info = CallInfo {
            callee,
            positional: Vec::new(),
            has_spread: false,
            at: self.src.at(node),
        };
        for arg in &arguments {
            if arg.kind() == "variadic_argument" {
                info.has_spread = true;
            }
            info.positional.push(literal_of(*arg, &self.src));
        }
        if info.callee == FIRST_NON_EMPTY {
            // `cmp.Or(os.Getenv("X"), "d")`: every argument but the last has
            // the ones after it to fall back to.
            for arg in arguments.iter().take(arguments.len().saturating_sub(1)) {
                self.guarded.insert(transparent(*arg).id());
            }
            if let Some(default) = info.positional.last().and_then(Literal::as_str) {
                self.out.env_defaults.push(default.to_string());
            }
        }
        if ENV_READ_CALLS.contains(&info.callee.as_str())
            && let Some(name) = info.positional.first().and_then(Literal::as_str)
        {
            self.out.env_reads.push(EnvRead {
                name: name.to_string(),
                guarded: info.callee == PRESENCE_READ || self.guarded.contains(&node.id()),
                stored_in: self.stored_in.get(&node.id()).cloned(),
                at: info.at.clone(),
            });
        }
        self.out.calls.push(info);
    }

    fn composite(&mut self, node: Node) {
        let Some(type_name) = node
            .child_by_field_name("type")
            .and_then(|t| type_text(t, &self.src))
        else {
            return;
        };
        let mut fields = Vec::new();
        if let Some(body) = node.child_by_field_name("body") {
            let mut cursor = body.walk();
            for element in body.named_children(&mut cursor) {
                if element.kind() != "keyed_element" {
                    continue;
                }
                let key = element
                    .child_by_field_name("key")
                    .and_then(|k| self.src.text(k))
                    .map(|k| k.trim().to_string());
                let value = element
                    .child_by_field_name("value")
                    .and_then(|v| v.named_child(0))
                    .map_or(Literal::Other, |v| literal_of(v, &self.src));
                if let Some(key) = key {
                    fields.push((key, value));
                }
            }
        }
        self.out.composites.push(Composite {
            type_name,
            fields,
            at: self.src.at(node),
        });
    }

    /// Pairs the names in `names_field` with the values in `values_field`,
    /// and notes which variable an env read is stored in.
    fn bind_lists(&mut self, node: Node, names_field: &str, values_field: &str) {
        let names = list_items(node, names_field);
        let values = list_items(node, values_field);
        let is_assignment = node.kind() == "assignment_statement";
        if is_assignment
            && node
                .child_by_field_name("operator")
                .and_then(|o| self.src.text(o))
                .is_some_and(|o| o != "=")
        {
            return;
        }
        for (name, value) in names.iter().zip(values.iter()) {
            if name.kind() != "identifier" {
                continue;
            }
            // `_` discards the value: nothing is stored.
            let Some(name_text) = self.src.text(*name).filter(|n| n != "_") else {
                continue;
            };
            let value = transparent(*value);
            if value.kind() == "call_expression" {
                self.stored_in.insert(value.id(), name_text.clone());
            }
            self.out.bindings.push(Binding {
                name: name_text,
                value: literal_of(value, &self.src),
                at: self.src.at(node),
            });
        }
    }

    /// `var sessions = map[string]T{}`, `var history []string`,
    /// `var store sync.Map`, `var cache = make(map[string]T)`.
    fn package_container(&mut self, node: Node) {
        let declared_type = node.child_by_field_name("type");
        let values = list_items(node, "value");
        let typed_container = declared_type.is_some_and(|t| {
            CONTAINER_TYPES.contains(&t.kind())
                || type_text(t, &self.src).is_some_and(|t| t == SYNC_MAP)
        });
        let names = list_items(node, "name");
        for (i, name) in names.iter().enumerate() {
            let container = typed_container
                || values
                    .get(i)
                    .is_some_and(|v| is_container(transparent(*v), &self.src));
            if container && let Some(name_text) = self.src.text(*name) {
                self.out.package_containers.push(Fact {
                    value: name_text,
                    at: self.src.at(node),
                });
            }
        }
    }

    /// `sessions[k] = v` and `history = append(history, m)`.
    fn function_write(&mut self, node: Node) {
        let lefts = list_items(node, "left");
        let rights = list_items(node, "right");
        for (i, left) in lefts.iter().enumerate() {
            if left.kind() == "index_expression" {
                self.write_into_index(node, *left);
            } else if left.kind() == "identifier"
                && let Some(right) = rights.get(i)
                && appends_to(transparent(*right), *left, &self.src)
                && let Some(name) = self.src.text(*left)
            {
                self.out.function_writes.push(Fact {
                    value: name,
                    at: self.src.at(node),
                });
            }
        }
    }

    fn write_into_index(&mut self, node: Node, target: Node) {
        if target.kind() == "index_expression"
            && let Some(operand) = target.child_by_field_name("operand")
            && operand.kind() == "identifier"
            && let Some(name) = self.src.text(operand)
        {
            self.out.function_writes.push(Fact {
                value: name,
                at: self.src.at(node),
            });
        }
    }

    /// `store.Store(k, v)` on a bare name, and `delete(sessions, k)`.
    fn mutating_call(&mut self, node: Node) {
        let Some(function) = node.child_by_field_name("function") else {
            return;
        };
        let target = match function.kind() {
            "selector_expression" => {
                let mutates = function
                    .child_by_field_name("field")
                    .and_then(|f| self.src.text(f))
                    .is_some_and(|m| MUTATING_METHODS.contains(&m.as_str()));
                function.child_by_field_name("operand").filter(|_| mutates)
            }
            "identifier" if self.src.text(function).as_deref() == Some("delete") => node
                .child_by_field_name("arguments")
                .and_then(|a| a.named_child(0)),
            _ => None,
        };
        if let Some(target) = target
            && target.kind() == "identifier"
            && let Some(name) = self.src.text(target)
        {
            self.out.function_writes.push(Fact {
                value: name,
                at: self.src.at(node),
            });
        }
    }

    /// `v == ""`, `v != ""`, `len(v) == 0`: `v` is tested for being unset. An
    /// env read compared directly (`os.Getenv("X") != ""`) is guarded.
    fn empty_check(&mut self, node: Node) {
        let operator = node
            .child_by_field_name("operator")
            .and_then(|o| self.src.text(o));
        if !matches!(operator.as_deref(), Some("==" | "!=" | ">" | "<")) {
            return;
        }
        let (Some(left), Some(right)) = (
            node.child_by_field_name("left").map(transparent),
            node.child_by_field_name("right").map(transparent),
        ) else {
            return;
        };
        for (side, other) in [(left, right), (right, left)] {
            if !is_empty_value(other, &self.src) {
                continue;
            }
            let tested = match side.kind() {
                "call_expression"
                    if side
                        .child_by_field_name("function")
                        .and_then(|f| self.src.text(f))
                        .as_deref()
                        == Some("len") =>
                {
                    side.child_by_field_name("arguments")
                        .and_then(|a| a.named_child(0))
                        .map(transparent)
                }
                _ => Some(side),
            };
            let Some(tested) = tested else {
                continue;
            };
            match tested.kind() {
                "identifier" => {
                    if let Some(name) = self.src.text(tested) {
                        self.out.checked_for_empty.insert(name);
                    }
                }
                "call_expression" => {
                    self.guarded.insert(tested.id());
                }
                _ => {}
            }
        }
    }

    fn string(&mut self, node: Node) {
        if self.not_values.contains(&node.id()) {
            return;
        }
        if let Some(value) = string_value(node, &self.src) {
            self.out.strings.push(Fact {
                value,
                at: self.src.at(node),
            });
        }
    }
}

/// The node inside any parentheses.
fn transparent(node: Node) -> Node {
    let mut current = node;
    while current.kind() == "parenthesized_expression" {
        match current.named_child(0) {
            Some(inner) => current = inner,
            None => break,
        }
    }
    current
}

/// The items of an `expression_list` field, or the field's one node.
fn list_items<'t>(node: Node<'t>, field: &str) -> Vec<Node<'t>> {
    let mut cursor = node.walk();
    let direct: Vec<Node> = node.children_by_field_name(field, &mut cursor).collect();
    direct
        .into_iter()
        .flat_map(|n| {
            if n.kind() == "expression_list" {
                let mut cursor = n.walk();
                n.named_children(&mut cursor)
                    .filter(|c| c.kind() != "comment")
                    .collect::<Vec<_>>()
            } else {
                vec![n]
            }
        })
        .collect()
}

/// `""` or `0`: the value an unset variable reads as.
fn is_empty_value(node: Node, src: &Src) -> bool {
    match node.kind() {
        "interpreted_string_literal" | "raw_string_literal" => {
            string_value(node, src).is_some_and(|s| s.is_empty())
        }
        "int_literal" => src.text(node).as_deref() == Some("0"),
        _ => false,
    }
}

/// `append(name, ...)`, assigned back to `name`.
fn appends_to(value: Node, name: Node, src: &Src) -> bool {
    value.kind() == "call_expression"
        && value
            .child_by_field_name("function")
            .and_then(|f| src.text(f))
            .as_deref()
            == Some("append")
        && value
            .child_by_field_name("arguments")
            .and_then(|a| a.named_child(0))
            .and_then(|first| src.text(first))
            == src.text(name)
}

/// `map[K]V{}`, `[]T{}`, `make(map[K]V)`, `make([]T, 0)`.
fn is_container(node: Node, src: &Src) -> bool {
    match node.kind() {
        "composite_literal" => node
            .child_by_field_name("type")
            .is_some_and(|t| CONTAINER_TYPES.contains(&t.kind())),
        "call_expression" => {
            let is_make = node
                .child_by_field_name("function")
                .and_then(|f| src.text(f))
                .as_deref()
                == Some("make");
            is_make
                && node
                    .child_by_field_name("arguments")
                    .and_then(|a| a.named_child(0))
                    .is_some_and(|t| CONTAINER_TYPES.contains(&t.kind()))
        }
        _ => false,
    }
}

/// A struct literal's type as written, without type arguments: `http.Server`.
fn type_text(node: Node, src: &Src) -> Option<String> {
    let node = if node.kind() == "generic_type" {
        node.child_by_field_name("type")?
    } else {
        node
    };
    match node.kind() {
        "type_identifier" | "qualified_type" | "identifier" => {
            Some(src.text(node)?.split_whitespace().collect())
        }
        _ => None,
    }
}

fn literal_of(node: Node, src: &Src) -> Literal {
    let node = transparent(node);
    match node.kind() {
        "int_literal" => src
            .text(node)
            .and_then(|t| t.replace('_', "").parse().ok())
            .map_or(Literal::Other, Literal::Int),
        "interpreted_string_literal" | "raw_string_literal" => {
            string_value(node, src).map_or(Literal::Other, Literal::Str)
        }
        "identifier" | "selector_expression" => {
            dotted_text(node, src).map_or(Literal::Other, Literal::Name)
        }
        "call_expression" => {
            let Some(callee) = node
                .child_by_field_name("function")
                .and_then(|f| dotted_text(f, src))
            else {
                return Literal::Other;
            };
            if callee == FIRST_NON_EMPTY
                && let Some(env) = env_default(node, src)
            {
                return env;
            }
            let first_str = node.child_by_field_name("arguments").and_then(|args| {
                let mut cursor = args.walk();
                args.named_children(&mut cursor)
                    .find(|a| {
                        matches!(
                            a.kind(),
                            "interpreted_string_literal" | "raw_string_literal"
                        )
                    })
                    .and_then(|a| string_value(a, src))
            });
            Literal::Call { callee, first_str }
        }
        _ => Literal::Other,
    }
}

/// `cmp.Or(os.Getenv("X"), "5000")`: the env var and the literal after it.
fn env_default(call: Node, src: &Src) -> Option<Literal> {
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let args: Vec<Node> = args
        .named_children(&mut cursor)
        .filter(|a| a.kind() != "comment")
        .collect();
    let [read, .., fallback] = args[..] else {
        return None;
    };
    let read = transparent(read);
    let callee = dotted_text(read.child_by_field_name("function")?, src)?;
    if !ENV_READ_CALLS.contains(&callee.as_str()) {
        return None;
    }
    let var = string_value(read.child_by_field_name("arguments")?.named_child(0)?, src)?;
    let default = match transparent(fallback).kind() {
        "interpreted_string_literal" | "raw_string_literal" => {
            string_value(transparent(fallback), src)?
        }
        _ => return None,
    };
    Some(Literal::EnvDefault { var, default })
}

/// The text of a string literal: escapes in an interpreted string decoded,
/// a raw string as written.
fn string_value(node: Node, src: &Src) -> Option<String> {
    let mut cursor = node.walk();
    let mut text = String::new();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "interpreted_string_literal_content" | "raw_string_literal_content" => {
                text.push_str(&src.text(child)?);
            }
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

/// Flattens `a.b.c` to a dotted path. A call in the chain keeps its
/// parentheses, since Go chains builders (`cmd.Flags().IntVar`,
/// `otel.Tracer("x").Start`): its tail and root are still the names that
/// matter. `None` for an index or any other expression.
///
/// A selector chain is a left spine, so this descends `operand` in a loop.
fn dotted_text(node: Node, src: &Src) -> Option<String> {
    let mut segments: Vec<String> = Vec::new();
    let mut called = false;
    let mut current = transparent(node);
    loop {
        let segment = match current.kind() {
            "identifier" | "package_identifier" | "field_identifier" | "type_identifier" => {
                Some(src.text(current)?)
            }
            "selector_expression" => Some(src.text(current.child_by_field_name("field")?)?),
            "call_expression" => None,
            _ => return None,
        };
        match segment {
            Some(segment) => {
                segments.push(if called {
                    format!("{segment}()")
                } else {
                    segment
                });
                called = false;
            }
            None => called = true,
        }
        current = match current.kind() {
            "selector_expression" => transparent(current.child_by_field_name("operand")?),
            "call_expression" => transparent(current.child_by_field_name("function")?),
            _ => break,
        };
    }
    segments.reverse();
    Some(segments.join("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> GoFile {
        parse_go("main.go", source).expect("parser builds")
    }

    fn values(facts: &[Fact<String>]) -> Vec<&str> {
        facts.iter().map(|f| f.value.as_str()).collect()
    }

    fn reads(f: &GoFile) -> Vec<(&str, bool, Option<&str>)> {
        f.env_reads
            .iter()
            .map(|r| (r.name.as_str(), r.guarded, r.stored_in.as_deref()))
            .collect()
    }

    #[test]
    fn calls_resolve_to_dotted_callees_with_literal_arguments() {
        let f = parse(
            "package main\nfunc main() {\n\thttp.ListenAndServe(\":5000\", mux)\n\tfmt.Sprintf(\"0.0.0.0:%d\", port)\n}\n",
        );
        assert_eq!(f.calls[0].callee, "http.ListenAndServe");
        assert_eq!(f.calls[0].positional[0], Literal::Str(":5000".into()));
        assert_eq!(f.calls[0].positional[1], Literal::Name("mux".into()));
        assert_eq!(f.calls[0].at.line, 3);
        assert_eq!(f.calls[1].callee_tail(), "Sprintf");
    }

    #[test]
    fn a_call_in_a_chain_keeps_its_parentheses() {
        let f = parse(
            "package main
func main() {
	cmd.Flags().IntVar(&p, \"port\", 1, \"\")
}
",
        );
        let chained = f
            .calls
            .iter()
            .find(|c| c.callee_tail() == "IntVar")
            .unwrap();
        assert_eq!(chained.callee, "cmd.Flags().IntVar");
        assert_eq!(chained.callee_root(), "cmd");
    }

    #[test]
    fn imports_keep_their_path_and_alias() {
        let f = parse(
            "package main\nimport (\n\t\"net/http\"\n\toai \"github.com/sashabaranov/go-openai\"\n\t_ \"embed\"\n)\n",
        );
        assert_eq!(
            f.imports,
            [
                Import {
                    path: "net/http".into(),
                    alias: None
                },
                Import {
                    path: "github.com/sashabaranov/go-openai".into(),
                    alias: Some("oai".into())
                },
                Import {
                    path: "embed".into(),
                    alias: None
                },
            ]
        );
        assert!(
            f.strings.is_empty(),
            "import paths are not values: {:?}",
            f.strings
        );
    }

    #[test]
    fn comments_and_struct_tags_are_not_values() {
        let f = parse(
            "package main\n// http.ListenAndServe(\"127.0.0.1:5000\", nil)\ntype T struct {\n\tPort int `json:\"port\"`\n}\n",
        );
        assert!(f.calls.is_empty());
        assert!(f.strings.is_empty(), "{:?}", f.strings);
    }

    #[test]
    fn struct_literals_record_their_fields() {
        let f =
            parse("package main\nvar s = &http.Server{Addr: \"127.0.0.1:8000\", Handler: mux}\n");
        let server = &f.composites[0];
        assert_eq!(server.type_name, "http.Server");
        assert_eq!(server.type_tail(), "Server");
        assert_eq!(
            server.field("Addr"),
            Some(&Literal::Str("127.0.0.1:8000".into()))
        );
    }

    /// The platform's own Go agents test the value against `""` and fall back.
    #[test]
    fn env_reads_know_their_guards() {
        let f = parse(
            "package main\n\
             func load() {\n\
             \tbase := os.Getenv(\"OPENAI_BASE_URL\")\n\
             \tif base == \"\" {\n\
             \t\tbase = \"https://api.openai.com/v1\"\n\
             \t}\n\
             \tkey := os.Getenv(\"OPENAI_API_KEY\")\n\
             \tif _, ok := os.LookupEnv(\"DEBUG\"); ok {}\n\
             \tregion := cmp.Or(os.Getenv(\"REGION\"), \"eu\")\n\
             \tif os.Getenv(\"TRACE\") != \"\" {}\n\
             }\n",
        );
        assert_eq!(
            reads(&f),
            [
                ("OPENAI_BASE_URL", false, Some("base")),
                ("OPENAI_API_KEY", false, Some("key")),
                ("DEBUG", true, None),
                ("REGION", true, None),
                ("TRACE", true, None),
            ]
        );
        assert!(f.checked_for_empty.contains("base"));
        assert!(!f.checked_for_empty.contains("key"));
        assert_eq!(f.env_defaults, ["eu"]);
        let fallback = f
            .bindings
            .iter()
            .find(|b| b.value == Literal::Str("https://api.openai.com/v1".into()));
        assert_eq!(fallback.map(|b| b.name.as_str()), Some("base"));
    }

    #[test]
    fn package_containers_and_handler_writes_are_collected() {
        let f = parse(
            "package main\n\
             var sessions = map[string]string{}\n\
             var history []string\n\
             var store sync.Map\n\
             var cache = make(map[string]int)\n\
             var limit = 5\n\
             func handle(k, v string) {\n\
             \tsessions[k] = v\n\
             \thistory = append(history, v)\n\
             \tstore.Store(k, v)\n\
             \tdelete(cache, k)\n\
             \tcache[k]++\n\
             }\n",
        );
        assert_eq!(
            values(&f.package_containers),
            ["sessions", "history", "store", "cache"]
        );
        assert_eq!(
            values(&f.function_writes),
            ["sessions", "history", "store", "cache", "cache"]
        );
        assert_eq!(f.function_writes[0].at.line, 8);
    }

    /// A map filled where it is declared is setup, not a write per request.
    #[test]
    fn package_level_values_are_not_writes() {
        let f = parse("package main\nvar reg = map[string]int{\"a\": 1}\n");
        assert!(f.function_writes.is_empty());
    }

    #[test]
    fn raw_and_escaped_strings_read_as_their_value() {
        let f = parse("package main\nvar a = `/data/state.json`\nvar b = \"x\\ty\"\n");
        assert_eq!(values(&f.strings), ["/data/state.json", "x\ty"]);
    }

    #[test]
    fn broken_source_is_flagged_and_still_read() {
        let f = parse("package main\nimport \"net/http\"\nfunc broken( {\n");
        assert!(!f.parse_ok);
        assert_eq!(f.imports[0].path, "net/http");
    }

    #[test]
    fn deep_nesting_does_not_exhaust_the_stack() {
        const DEPTH: usize = 8_000;
        for body in [
            format!("x := {}1{}", "(".repeat(DEPTH), ")".repeat(DEPTH)),
            format!("x := {}1{}", "f(".repeat(DEPTH), ")".repeat(DEPTH)),
            format!("x := a{}.Run()", ".b".repeat(DEPTH)),
        ] {
            let source = format!("package main\nfunc main() {{\n\t{body}\n}}\n");
            assert!(parse_go("main.go", &source).is_some());
        }
    }
}
