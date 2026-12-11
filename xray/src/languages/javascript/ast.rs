//! JavaScript and TypeScript source read from a real parse tree, never a text
//! scan, for the same reason as the Python reader (`../python/ast.rs`): a
//! comment, a JSDoc block or a `"use strict"` directive is a different node
//! kind from a call or a value, so text that merely looks like code never
//! reads as code.
//!
//! One walker serves three grammars. TypeScript and TSX are JavaScript plus
//! type syntax; the node kinds this walker reads are named the same in all
//! three, and the type-only wrappers (`x as T`, `x satisfies T`, `x!`) are
//! looked through.

use std::collections::HashSet;

use tree_sitter::{Language, Node, Parser};

use crate::facts::{Fact, locate};
use crate::schema::Location;

/// Which grammar a file is parsed with, chosen by its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    JavaScript,
    TypeScript,
    Tsx,
}

impl Dialect {
    /// `.js .mjs .cjs .jsx` are JavaScript (its grammar reads JSX), `.ts .mts
    /// .cts` TypeScript, `.tsx` TSX. Anything else is not read.
    pub fn for_path(path: &str) -> Option<Dialect> {
        let extension = path.rsplit_once('.')?.1.to_ascii_lowercase();
        match extension.as_str() {
            "js" | "mjs" | "cjs" | "jsx" => Some(Dialect::JavaScript),
            "ts" | "mts" | "cts" => Some(Dialect::TypeScript),
            "tsx" => Some(Dialect::Tsx),
            _ => None,
        }
    }

    fn language(self) -> Language {
        match self {
            Dialect::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Dialect::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Dialect::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        }
    }
}

/// A literal value in an argument or binding. Anything this parse does not
/// evaluate is `Other`, never a guessed value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Int(i64),
    Str(String),
    /// `null` or `undefined`: written like a value, supplies none.
    Absent,
    /// An object literal, one level of values deep (`{ port: 8000 }`). A
    /// spread inside it is the key `...`, since it may carry any key.
    Object(Vec<(String, Literal)>),
    /// An env var with a number to fall back to:
    /// `process.env.WEBHOOK_PORT || 42424`, `Number(process.env.P ?? "3000")`.
    EnvDefault {
        var: String,
        default: i64,
    },
    Other,
}

/// The key an object literal's spread is recorded under.
pub const SPREAD_KEY: &str = "...";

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

    /// An integer written as one or quoted: `listen("5000")` is as hardcoded
    /// as `listen(5000)`.
    pub fn as_int_lenient(&self) -> Option<i64> {
        match self {
            Literal::Int(n) => Some(*n),
            Literal::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&[(String, Literal)]> {
        match self {
            Literal::Object(entries) => Some(entries),
            _ => None,
        }
    }

    /// The value of `key` in an object literal.
    pub fn property(&self, key: &str) -> Option<&Literal> {
        self.as_object()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
}

/// One call site, `f(...)` or `new F(...)`, with its callee as a dotted path.
#[derive(Debug, Clone)]
pub struct CallInfo {
    pub callee: String,
    pub positional: Vec<Literal>,
    /// True when an argument is spread (`f(...args)`): any argument may then
    /// come from a value this parse cannot see.
    pub has_spread: bool,
    pub at: Location,
}

impl CallInfo {
    /// The final segment of the callee: `listen` for `app.listen`.
    pub fn callee_tail(&self) -> &str {
        self.callee.rsplit('.').next().unwrap_or(&self.callee)
    }

    /// The first segment of the callee: `axios` for `axios.post`.
    pub fn callee_root(&self) -> &str {
        self.callee.split('.').next().unwrap_or(&self.callee)
    }

    /// The first object-literal argument.
    pub fn object_arg(&self) -> Option<&Literal> {
        self.positional
            .iter()
            .find(|arg| matches!(arg, Literal::Object(_)))
    }
}

/// A name bound by an import: `import OpenAI from "openai"` binds `OpenAI`
/// to `("openai", "default")`; `const { Anthropic: A } = require(...)` binds
/// `A` to `("@anthropic-ai/sdk", "Anthropic")`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub module: String,
    /// `default`, `*` for a namespace import, or the exported name.
    pub imported: String,
    pub local: String,
}

/// The imported name a default import or `require` binds.
pub const DEFAULT_EXPORT: &str = "default";
/// The imported name a namespace import (`import * as x`) binds.
pub const NAMESPACE: &str = "*";

/// A `const|let|var name = <value>` declaration.
#[derive(Debug, Clone)]
pub struct Declaration {
    pub name: String,
    pub value: Literal,
    pub at: Location,
}

/// A read of one environment variable.
#[derive(Debug, Clone)]
pub struct EnvRead {
    pub name: String,
    /// The read cannot fail on an unset variable: it has a fallback
    /// (`process.env.X ?? "d"`, `const { X = "d" } = process.env`) or only
    /// tests for presence (`if (process.env.X)`).
    pub guarded: bool,
    pub at: Location,
}

/// What one parsed file holds.
#[derive(Debug, Default)]
pub struct JsFile {
    /// Relative to the agent root.
    pub path: String,
    /// Every module the file loads: `import`, `export ... from`, `require()`
    /// and `import()` specifiers.
    pub imports: Vec<String>,
    pub bindings: Vec<Binding>,
    pub calls: Vec<CallInfo>,
    /// String literals used as values. Directives (`"use strict"`) and module
    /// specifiers are never here. A template with substitutions contributes
    /// its literal prefix: `` `/data/${id}.json` `` is `/data/`.
    pub strings: Vec<Fact<String>>,
    pub declarations: Vec<Declaration>,
    pub env_reads: Vec<EnvRead>,
    /// String fallbacks of env reads: `process.env.X ?? "d"` gives `d`.
    pub env_defaults: Vec<String>,
    /// Object literals shaped like an A2A agent card, or declared as one.
    pub agent_cards: Vec<Location>,
    /// An object literal sets a `traceparent` key: the header forwarded by
    /// hand.
    pub sets_traceparent: bool,
    /// Containers bound at module level, shared by every request:
    /// `const sessions = new Map()`, `const history = []`.
    pub module_containers: Vec<Fact<String>>,
    /// Writes, inside a function, into a container named by a bare
    /// identifier: `sessions.set(k, v)`, `history.push(m)`, `cache[k] = v`.
    pub function_writes: Vec<Fact<String>>,
    /// False when the parse tree contains error nodes.
    pub parse_ok: bool,
}

/// Parses one file with `dialect`'s grammar. `None` only when the parser
/// cannot be built; a file with syntax errors still yields what its partial
/// tree holds, with `parse_ok: false`.
pub fn parse(path: &str, source: &str, dialect: Dialect) -> Option<JsFile> {
    let mut parser = Parser::new();
    parser.set_language(&dialect.language()).ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    let mut out = JsFile {
        path: path.to_string(),
        parse_ok: !root.has_error(),
        ..Default::default()
    };
    let mut walk = Walk {
        src: Src { path, text: source },
        out: &mut out,
        not_values: HashSet::new(),
        guarded: HashSet::new(),
    };
    walk.run(root);
    Some(out)
}

/// The file being walked: its text, and its path for locations.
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

/// Where a statement runs: once at load (module, class body) or on every
/// call (function).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Module,
    Class,
    Function,
}

/// Node kinds whose body runs per call.
const FUNCTION_KINDS: &[&str] = &[
    "function_declaration",
    "function_expression",
    "arrow_function",
    "method_definition",
    "generator_function",
    "generator_function_declaration",
];

const CLASS_KINDS: &[&str] = &["class_declaration", "class", "abstract_class_declaration"];

/// Where `process.env`-style reads come from: Node, and Bun's alias of it.
const ENV_OBJECTS: &[&str] = &["process.env", "Bun.env"];

/// Calls that read one env var by name: Deno's `Deno.env.get("X")`.
const ENV_READ_CALLS: &[&str] = &["Deno.env.get"];

/// Operators whose right side is the left side's fallback.
const FALLBACK_OPERATORS: &[&str] = &["||", "??"];

/// Keys that mark an object literal as an A2A agent card when it also has
/// `skills`: an agent card is the one object that carries both.
const CARD_MARKER_KEYS: &[&str] = &[
    "protocolVersion",
    "defaultInputModes",
    "defaultOutputModes",
    "preferredTransport",
    "capabilities",
];
const CARD_TYPE: &str = "AgentCard";

/// Constructors that make a container: `new Map()`, `new Set()`.
const CONTAINER_CONSTRUCTORS: &[&str] = &["Map", "Set", "WeakMap", "Array"];

/// Methods that change the container they are called on.
const MUTATING_METHODS: &[&str] = &[
    "set", "push", "unshift", "splice", "add", "delete", "clear", "fill",
];

/// Wrappers that do not change a value: parentheses, and TypeScript's type
/// assertions. Read through to the expression inside.
const TRANSPARENT_KINDS: &[&str] = &[
    "parenthesized_expression",
    "as_expression",
    "satisfies_expression",
    "non_null_expression",
    "await_expression",
];

/// Object literals are read this many levels deep; deeper values are `Other`.
/// The bound keeps the read off the stack for any nesting a file chooses.
const MAX_OBJECT_DEPTH: usize = 2;

struct Walk<'a, 'f> {
    src: Src<'a>,
    out: &'f mut JsFile,
    /// Strings that are not values: directives and module specifiers.
    not_values: HashSet<usize>,
    /// Env reads with a fallback or a presence test, marked by their parent
    /// before they are visited.
    guarded: HashSet<usize>,
}

impl Walk<'_, '_> {
    /// Pre-order over an explicit worklist, never recursion: nesting depth in
    /// uploaded source is chosen by its author, and a stack overflow aborts
    /// the whole server (see `walk_tree` in `../python/ast.rs`). Children are
    /// pushed reversed, so they are visited in reading order.
    fn run(&mut self, root: Node) {
        let mut pending = vec![(root, Scope::Module)];
        let mut children: Vec<Node> = Vec::new();
        while let Some((node, scope)) = pending.pop() {
            self.visit(node, scope);
            let kind = node.kind();
            let child_scope = if FUNCTION_KINDS.contains(&kind) {
                Scope::Function
            } else if CLASS_KINDS.contains(&kind) {
                Scope::Class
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
            "import_statement" | "export_statement" => self.import(node),
            "expression_statement" => {
                // `"use strict";` and other bare strings are never values.
                if let Some(child) = node.named_child(0)
                    && child.kind() == "string"
                {
                    self.not_values.insert(child.id());
                }
            }
            "call_expression" | "new_expression" => {
                self.call(node);
                if scope == Scope::Function {
                    self.mutating_call(node);
                }
            }
            "variable_declarator" => self.declarator(node, scope),
            "assignment_expression" | "augmented_assignment_expression"
                if scope == Scope::Function =>
            {
                if let Some(left) = node.child_by_field_name("left") {
                    self.function_write(node, left);
                }
            }
            "update_expression" if scope == Scope::Function => {
                if let Some(argument) = node.child_by_field_name("argument") {
                    self.function_write(node, argument);
                }
            }
            "binary_expression" => self.fallback(node),
            "ternary_expression" | "if_statement" | "while_statement" => {
                if let Some(condition) = node.child_by_field_name("condition") {
                    self.guarded.insert(transparent(condition).id());
                }
            }
            "unary_expression" => {
                // `!process.env.X` and `typeof process.env.X` test presence.
                if let Some(argument) = node.child_by_field_name("argument") {
                    self.guarded.insert(transparent(argument).id());
                }
            }
            "member_expression" | "subscript_expression" => self.env_read(node),
            "object" => self.object(node),
            "string" | "template_string" => self.string(node),
            _ => {}
        }
    }

    /// `import x from "m"`, `import * as x from "m"`, `import { a as b } from
    /// "m"`, `import "m"`, `export * from "m"`.
    fn import(&mut self, node: Node) {
        let Some(source) = node.child_by_field_name("source") else {
            return;
        };
        self.not_values.insert(source.id());
        let Some(module) = string_value(source, &self.src) else {
            return;
        };
        self.out.imports.push(module.clone());
        let mut cursor = node.walk();
        let clauses: Vec<Node> = node
            .named_children(&mut cursor)
            .filter(|c| c.kind() == "import_clause")
            .collect();
        for clause in clauses {
            let mut cursor = clause.walk();
            for part in clause.named_children(&mut cursor) {
                match part.kind() {
                    "identifier" => self.bind(&module, DEFAULT_EXPORT, part),
                    "namespace_import" => {
                        if let Some(name) = first_named(part, "identifier") {
                            self.bind(&module, NAMESPACE, name);
                        }
                    }
                    "named_imports" => {
                        let mut cursor = part.walk();
                        for specifier in part.named_children(&mut cursor) {
                            if specifier.kind() != "import_specifier" {
                                continue;
                            }
                            let Some(name) = specifier.child_by_field_name("name") else {
                                continue;
                            };
                            let local = specifier.child_by_field_name("alias").unwrap_or(name);
                            if let Some(imported) = name_text(name, &self.src) {
                                self.bind(&module, &imported, local);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn bind(&mut self, module: &str, imported: &str, local: Node) {
        if let Some(local) = self.src.text(local) {
            self.out.bindings.push(Binding {
                module: module.to_string(),
                imported: imported.to_string(),
                local,
            });
        }
    }

    fn call(&mut self, node: Node) {
        let callee_node = node
            .child_by_field_name("function")
            .or_else(|| node.child_by_field_name("constructor"));
        let Some(callee_node) = callee_node else {
            return;
        };
        let arguments = node.child_by_field_name("arguments");
        // `require("m")` and `import("m")` load a module; their argument is a
        // specifier, not a value.
        if matches!(callee_node.kind(), "import" | "identifier")
            && matches!(
                self.src.text(callee_node).as_deref(),
                Some("require" | "import")
            )
            && let Some(specifier) = arguments.and_then(|a| first_argument(a))
            && specifier.kind() == "string"
        {
            self.not_values.insert(specifier.id());
            if let Some(module) = string_value(specifier, &self.src) {
                self.out.imports.push(module);
            }
            return;
        }
        let Some(callee) = dotted_text(callee_node, &self.src) else {
            return;
        };
        let mut info = CallInfo {
            callee,
            positional: Vec::new(),
            has_spread: false,
            at: self.src.at(node),
        };
        if let Some(arguments) = arguments {
            let mut cursor = arguments.walk();
            for arg in arguments.named_children(&mut cursor) {
                match arg.kind() {
                    "comment" => {}
                    "spread_element" => info.has_spread = true,
                    _ => info.positional.push(literal_of(arg, &self.src)),
                }
            }
        }
        if ENV_READ_CALLS.contains(&info.callee.as_str())
            && let Some(name) = info.positional.first().and_then(Literal::as_str)
        {
            self.out.env_reads.push(EnvRead {
                name: name.to_string(),
                guarded: self.guarded.contains(&node.id()),
                at: info.at.clone(),
            });
        }
        self.out.calls.push(info);
    }

    /// `name = value`, a `require` binding, an env destructure, a typed
    /// agent card, and a module-level container.
    fn declarator(&mut self, node: Node, scope: Scope) {
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let value = node.child_by_field_name("value").map(transparent);
        if let Some(value) = value {
            if let Some(module) = required_module(value, &self.src) {
                self.require_bindings(&module, name);
            }
            if name.kind() == "object_pattern"
                && dotted_text(value, &self.src).is_some_and(|v| ENV_OBJECTS.contains(&v.as_str()))
            {
                self.env_destructure(name);
            }
        }
        if name.kind() != "identifier" {
            return;
        }
        let Some(name_text) = self.src.text(name) else {
            return;
        };
        // `const card: AgentCard = { ... }` builds a card; `const card:
        // AgentCard = await res.json()` only reads one.
        let declared_type = node
            .child_by_field_name("type")
            .and_then(|t| type_name(t, &self.src));
        if declared_type.as_deref() == Some(CARD_TYPE)
            && value.is_some_and(|v| v.kind() == "object")
        {
            self.out.agent_cards.push(self.src.at(node));
        }
        if scope == Scope::Module && value.is_some_and(|v| is_container(v, &self.src)) {
            self.out.module_containers.push(Fact {
                value: name_text.clone(),
                at: self.src.at(node),
            });
        }
        self.out.declarations.push(Declaration {
            name: name_text,
            value: value.map_or(Literal::Other, |v| literal_of(v, &self.src)),
            at: self.src.at(node),
        });
    }

    /// `const OpenAI = require("openai")` binds the default export;
    /// `const { OpenAI, Anthropic: A } = require(...)` binds each name.
    fn require_bindings(&mut self, module: &str, pattern: Node) {
        match pattern.kind() {
            "identifier" => self.bind(module, DEFAULT_EXPORT, pattern),
            "object_pattern" => {
                let mut cursor = pattern.walk();
                for part in pattern.named_children(&mut cursor) {
                    match part.kind() {
                        "shorthand_property_identifier_pattern" => {
                            if let Some(name) = self.src.text(part) {
                                self.bind(module, &name, part);
                            }
                        }
                        "pair_pattern" => {
                            let key = part.child_by_field_name("key");
                            let value = part.child_by_field_name("value");
                            if let (Some(key), Some(value)) = (key, value)
                                && value.kind() == "identifier"
                                && let Some(imported) = name_text(key, &self.src)
                            {
                                self.bind(module, &imported, value);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    /// `const { A, B = "d", C: c } = process.env`: each name is a read, and a
    /// default makes it one that cannot fail.
    fn env_destructure(&mut self, pattern: Node) {
        let mut cursor = pattern.walk();
        for part in pattern.named_children(&mut cursor) {
            let (key, default) = match part.kind() {
                "shorthand_property_identifier_pattern" => (Some(part), None),
                "object_assignment_pattern" => (
                    part.child_by_field_name("left"),
                    part.child_by_field_name("right"),
                ),
                "pair_pattern" => {
                    let value = part.child_by_field_name("value");
                    let default = value
                        .filter(|v| v.kind() == "assignment_pattern")
                        .and_then(|v| v.child_by_field_name("right"));
                    (part.child_by_field_name("key"), default)
                }
                _ => (None, None),
            };
            let Some(name) = key.and_then(|k| name_text(k, &self.src)) else {
                continue;
            };
            if let Some(default) = default
                && let Some(text) = literal_of(default, &self.src).as_str()
            {
                self.out.env_defaults.push(text.to_string());
            }
            self.out.env_reads.push(EnvRead {
                name,
                guarded: default.is_some(),
                at: self.src.at(part),
            });
        }
    }

    /// `process.env.X` and `process.env["X"]`.
    fn env_read(&mut self, node: Node) {
        let Some(object) = node.child_by_field_name("object") else {
            return;
        };
        if !dotted_text(object, &self.src).is_some_and(|o| ENV_OBJECTS.contains(&o.as_str())) {
            return;
        }
        let key = match node.kind() {
            "member_expression" => node
                .child_by_field_name("property")
                .and_then(|p| self.src.text(p)),
            _ => node
                .child_by_field_name("index")
                .filter(|i| i.kind() == "string")
                .and_then(|i| string_value(i, &self.src)),
        };
        if let Some(name) = key {
            self.out.env_reads.push(EnvRead {
                name,
                guarded: self.guarded.contains(&node.id()),
                at: self.src.at(node),
            });
        }
    }

    /// `left || right` and `left ?? right`: `left` has a fallback, and a
    /// string `right` is the value it falls back to.
    fn fallback(&mut self, node: Node) {
        let operator = node
            .child_by_field_name("operator")
            .and_then(|o| self.src.text(o));
        if !operator.is_some_and(|o| FALLBACK_OPERATORS.contains(&o.as_str())) {
            return;
        }
        let (Some(left), Some(right)) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        ) else {
            return;
        };
        let left = transparent(left);
        self.guarded.insert(left.id());
        if is_env_access(left, &self.src)
            && let Some(default) = literal_of(right, &self.src).as_str()
        {
            self.out.env_defaults.push(default.to_string());
        }
    }

    /// An object literal shaped like an agent card, or setting a
    /// `traceparent` key.
    fn object(&mut self, node: Node) {
        let keys = object_keys(node, &self.src);
        if keys.iter().any(|k| k.eq_ignore_ascii_case("traceparent")) {
            self.out.sets_traceparent = true;
        }
        let card_shaped = keys.iter().any(|k| k == "skills")
            && keys.iter().any(|k| CARD_MARKER_KEYS.contains(&k.as_str()));
        if card_shaped {
            self.out.agent_cards.push(self.src.at(node));
        }
    }

    fn string(&mut self, node: Node) {
        if self.not_values.contains(&node.id()) {
            return;
        }
        if let Some(value) =
            string_value(node, &self.src).or_else(|| template_prefix(node, &self.src))
        {
            self.out.strings.push(Fact {
                value,
                at: self.src.at(node),
            });
        }
    }

    /// `NAME.set(...)` and the other mutating methods on a bare name.
    fn mutating_call(&mut self, node: Node) {
        let Some(function) = node.child_by_field_name("function") else {
            return;
        };
        if function.kind() != "member_expression" {
            return;
        }
        let mutates = function
            .child_by_field_name("property")
            .and_then(|p| self.src.text(p))
            .is_some_and(|method| MUTATING_METHODS.contains(&method.as_str()));
        if mutates && let Some(object) = function.child_by_field_name("object") {
            self.write_into(node, object);
        }
    }

    /// `NAME[k] = v`, `NAME.k = v`, `NAME[k] += v`, `NAME[k]++`.
    fn function_write(&mut self, node: Node, target: Node) {
        if matches!(target.kind(), "subscript_expression" | "member_expression")
            && let Some(object) = target.child_by_field_name("object")
        {
            self.write_into(node, object);
        }
    }

    fn write_into(&mut self, node: Node, object: Node) {
        if object.kind() == "identifier"
            && let Some(name) = self.src.text(object)
        {
            self.out.function_writes.push(Fact {
                value: name,
                at: self.src.at(node),
            });
        }
    }
}

/// The node inside any parentheses and type assertions.
fn transparent(node: Node) -> Node {
    let mut current = node;
    while TRANSPARENT_KINDS.contains(&current.kind()) {
        let mut cursor = current.walk();
        let inner = current
            .named_children(&mut cursor)
            .find(|c| c.kind() != "comment");
        match inner {
            Some(inner) => current = inner,
            None => break,
        }
    }
    current
}

fn first_argument(arguments: Node) -> Option<Node> {
    let mut cursor = arguments.walk();
    arguments
        .named_children(&mut cursor)
        .find(|c| c.kind() != "comment")
}

fn first_named<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).find(|c| c.kind() == kind)
}

/// The module of `require("m")`, also when it is awaited or wrapped.
fn required_module(node: Node, src: &Src) -> Option<String> {
    if node.kind() != "call_expression" {
        return None;
    }
    let function = node.child_by_field_name("function")?;
    if src.text(function).as_deref() != Some("require") {
        return None;
    }
    let specifier = first_argument(node.child_by_field_name("arguments")?)?;
    string_value(specifier, src)
}

/// Is `node` a read of `process.env.X`, `process.env["X"]` or `Deno.env.get`?
fn is_env_access(node: Node, src: &Src) -> bool {
    match node.kind() {
        "member_expression" | "subscript_expression" => node
            .child_by_field_name("object")
            .and_then(|o| dotted_text(o, src))
            .is_some_and(|o| ENV_OBJECTS.contains(&o.as_str())),
        "call_expression" => node
            .child_by_field_name("function")
            .and_then(|f| dotted_text(f, src))
            .is_some_and(|f| ENV_READ_CALLS.contains(&f.as_str())),
        _ => false,
    }
}

/// `[]`, `{}`, `new Map()`, `new Set()`, `Object.create(null)`. A non-empty
/// object literal is a configuration far more often than a store, so it is
/// not one.
fn is_container(node: Node, src: &Src) -> bool {
    match node.kind() {
        "array" => true,
        "object" => {
            let mut cursor = node.walk();
            node.named_children(&mut cursor)
                .all(|c| c.kind() == "comment")
        }
        "new_expression" => node
            .child_by_field_name("constructor")
            .and_then(|c| src.text(c))
            .is_some_and(|c| CONTAINER_CONSTRUCTORS.contains(&c.as_str())),
        "call_expression" => node
            .child_by_field_name("function")
            .and_then(|f| dotted_text(f, src))
            .is_some_and(|f| f == "Object.create"),
        _ => false,
    }
}

/// The keys an object literal names, in order. A computed key names nothing
/// this parse can read.
fn object_keys(node: Node, src: &Src) -> Vec<String> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter_map(|entry| match entry.kind() {
            "pair" => entry
                .child_by_field_name("key")
                .and_then(|k| name_text(k, src)),
            "shorthand_property_identifier" | "method_definition" => entry
                .child_by_field_name("name")
                .and_then(|n| name_text(n, src))
                .or_else(|| src.text(entry)),
            _ => None,
        })
        .collect()
}

/// An identifier, property name or string used as a name.
fn name_text(node: Node, src: &Src) -> Option<String> {
    match node.kind() {
        "string" => string_value(node, src),
        "identifier"
        | "property_identifier"
        | "shorthand_property_identifier"
        | "shorthand_property_identifier_pattern"
        | "number" => src.text(node),
        _ => None,
    }
}

/// The type a declaration is annotated with: `AgentCard` for `: AgentCard`
/// and for `: AgentCard<X>`.
fn type_name(annotation: Node, src: &Src) -> Option<String> {
    let mut current = annotation;
    loop {
        match current.kind() {
            "type_identifier" | "identifier" => return src.text(current),
            "generic_type" => current = current.child_by_field_name("name")?,
            "nested_type_identifier" => {
                current = current.child_by_field_name("name")?;
            }
            _ => current = current.named_child(0)?,
        }
    }
}

/// The value of a literal. Objects are read `MAX_OBJECT_DEPTH` levels deep.
fn literal_of(node: Node, src: &Src) -> Literal {
    literal_at_depth(node, src, 0)
}

/// Calls that only convert a value: `Number(process.env.PORT ?? 3000)`.
const CONVERSIONS: &[&str] = &["Number", "parseInt", "parseFloat", "String"];

/// `process.env.X || 3000` and `process.env.X ?? "3000"`, through any
/// conversions, when the fallback is a number.
fn env_default(node: Node, src: &Src) -> Option<Literal> {
    let mut current = transparent(node);
    // Conversions stack linearly; a few levels is all real code writes.
    for _ in 0..3 {
        let is_conversion = current.kind() == "call_expression"
            && current
                .child_by_field_name("function")
                .and_then(|f| src.text(f))
                .is_some_and(|f| CONVERSIONS.contains(&f.as_str()));
        if !is_conversion {
            break;
        }
        current = transparent(first_argument(current.child_by_field_name("arguments")?)?);
    }
    if current.kind() != "binary_expression" {
        return None;
    }
    let operator = src.text(current.child_by_field_name("operator")?)?;
    if !FALLBACK_OPERATORS.contains(&operator.as_str()) {
        return None;
    }
    let read = transparent(current.child_by_field_name("left")?);
    if !is_env_access(read, src) || read.kind() == "call_expression" {
        return None;
    }
    let var = match read.kind() {
        "member_expression" => src.text(read.child_by_field_name("property")?)?,
        _ => string_value(read.child_by_field_name("index")?, src)?,
    };
    let fallback = transparent(current.child_by_field_name("right")?);
    let default = match fallback.kind() {
        "number" => src.text(fallback)?.replace('_', "").parse().ok()?,
        "string" => string_value(fallback, src)?.trim().parse().ok()?,
        _ => return None,
    };
    Some(Literal::EnvDefault { var, default })
}

fn literal_at_depth(node: Node, src: &Src, depth: usize) -> Literal {
    if let Some(env) = env_default(node, src) {
        return env;
    }
    let node = transparent(node);
    match node.kind() {
        "number" => src
            .text(node)
            .and_then(|t| t.replace('_', "").parse().ok())
            .map_or(Literal::Other, Literal::Int),
        "unary_expression" => {
            let negated = node
                .child_by_field_name("operator")
                .and_then(|o| src.text(o))
                .is_some_and(|o| o == "-");
            let argument = node.child_by_field_name("argument").map(transparent);
            match argument {
                Some(argument) if negated && argument.kind() == "number" => src
                    .text(argument)
                    .and_then(|t| t.replace('_', "").parse::<i64>().ok())
                    .map_or(Literal::Other, |n| Literal::Int(-n)),
                _ => Literal::Other,
            }
        }
        "string" | "template_string" => {
            string_value(node, src).map_or(Literal::Other, Literal::Str)
        }
        "null" | "undefined" => Literal::Absent,
        "object" if depth < MAX_OBJECT_DEPTH => Literal::Object(object_entries(node, src, depth)),
        // `new URL("http://...")` is the address it is built from.
        "new_expression" => {
            let is_url = node
                .child_by_field_name("constructor")
                .and_then(|c| src.text(c))
                .is_some_and(|c| c == "URL");
            let address = node
                .child_by_field_name("arguments")
                .and_then(first_argument)
                .and_then(|a| string_value(transparent(a), src));
            match address {
                Some(address) if is_url => Literal::Str(address),
                _ => Literal::Other,
            }
        }
        _ => Literal::Other,
    }
}

fn object_entries(node: Node, src: &Src, depth: usize) -> Vec<(String, Literal)> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter_map(|entry| match entry.kind() {
            "pair" => {
                let key = entry
                    .child_by_field_name("key")
                    .and_then(|k| name_text(k, src))?;
                let value = entry
                    .child_by_field_name("value")
                    .map_or(Literal::Other, |v| literal_at_depth(v, src, depth + 1));
                Some((key, value))
            }
            "shorthand_property_identifier" => src.text(entry).map(|k| (k, Literal::Other)),
            "spread_element" => Some((SPREAD_KEY.to_string(), Literal::Other)),
            _ => None,
        })
        .collect()
}

/// The text of a quoted string, or of a template with no substitutions.
/// `None` for a template that has them: its value is built at runtime.
fn string_value(node: Node, src: &Src) -> Option<String> {
    if !matches!(node.kind(), "string" | "template_string") {
        return None;
    }
    let mut cursor = node.walk();
    let mut text = String::new();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "string_fragment" => text.push_str(&src.text(child)?),
            "escape_sequence" => text.push_str(&unescape(&src.text(child)?)),
            "template_substitution" => return None,
            _ => {}
        }
    }
    Some(text)
}

/// The literal text before a template's first substitution, when there is
/// any: `` `/data/${id}` `` gives `/data/`.
fn template_prefix(node: Node, src: &Src) -> Option<String> {
    if node.kind() != "template_string" {
        return None;
    }
    let mut cursor = node.walk();
    let mut prefix = String::new();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "string_fragment" => prefix.push_str(&src.text(child)?),
            "template_substitution" => break,
            _ => {}
        }
    }
    (!prefix.is_empty()).then_some(prefix)
}

/// The character a simple escape stands for; any other escape is kept as
/// written.
fn unescape(escape: &str) -> String {
    match escape {
        "\\n" => "\n".into(),
        "\\t" => "\t".into(),
        "\\\"" => "\"".into(),
        "\\'" => "'".into(),
        "\\\\" => "\\".into(),
        "\\/" => "/".into(),
        other => other.to_string(),
    }
}

/// Flattens `a.b.c` (and `a?.b`, `this.a`) to a dotted path. `None` for a
/// callee that is a call result, a subscript or any other expression.
///
/// A member chain is a left spine, so this descends `object` in a loop.
fn dotted_text(node: Node, src: &Src) -> Option<String> {
    let mut segments: Vec<String> = Vec::new();
    let mut current = transparent(node);
    loop {
        match current.kind() {
            "identifier" | "this" | "super" | "property_identifier" => {
                segments.push(src.text(current)?);
                break;
            }
            "member_expression" => {
                segments.push(src.text(current.child_by_field_name("property")?)?);
                current = transparent(current.child_by_field_name("object")?);
            }
            _ => return None,
        }
    }
    segments.reverse();
    Some(segments.join("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn js(source: &str) -> JsFile {
        parse("index.js", source, Dialect::JavaScript).expect("parser builds")
    }

    fn ts(source: &str) -> JsFile {
        parse("index.ts", source, Dialect::TypeScript).expect("parser builds")
    }

    fn values(facts: &[Fact<String>]) -> Vec<&str> {
        facts.iter().map(|f| f.value.as_str()).collect()
    }

    fn reads(f: &JsFile) -> Vec<(&str, bool)> {
        f.env_reads
            .iter()
            .map(|r| (r.name.as_str(), r.guarded))
            .collect()
    }

    #[test]
    fn dialects_follow_the_extension() {
        assert_eq!(Dialect::for_path("a/b.mjs"), Some(Dialect::JavaScript));
        assert_eq!(Dialect::for_path("x.CTS"), Some(Dialect::TypeScript));
        assert_eq!(Dialect::for_path("App.tsx"), Some(Dialect::Tsx));
        assert_eq!(Dialect::for_path("main.py"), None);
        assert_eq!(Dialect::for_path("Makefile"), None);
    }

    #[test]
    fn calls_and_new_expressions_resolve_to_dotted_callees() {
        let f = js("app.listen(3000, \"0.0.0.0\");\nconst c = new OpenAI({ baseURL: u });\n");
        let callees: Vec<&str> = f.calls.iter().map(|c| c.callee.as_str()).collect();
        assert_eq!(callees, ["app.listen", "OpenAI"]);
        assert_eq!(f.calls[0].positional[0], Literal::Int(3000));
        assert_eq!(f.calls[0].positional[1].as_str(), Some("0.0.0.0"));
        assert_eq!(f.calls[0].at.line, 1);
        assert_eq!(f.calls[1].at.line, 2);
    }

    #[test]
    fn object_arguments_are_read_one_level_deep() {
        let f = js("fastify.listen({ port: 8000, host: \"::\", ...rest });\n");
        let arg = f.calls[0].object_arg().unwrap();
        assert_eq!(arg.property("port"), Some(&Literal::Int(8000)));
        assert_eq!(arg.property("host").and_then(Literal::as_str), Some("::"));
        assert!(arg.property(SPREAD_KEY).is_some());
    }

    #[test]
    fn imports_and_requires_record_modules_and_bindings() {
        let f = js("import OpenAI from \"openai\";\n\
                    import * as otel from \"@opentelemetry/api\";\n\
                    import { Anthropic as A } from \"@anthropic-ai/sdk\";\n\
                    import \"./side-effect.js\";\n\
                    const axios = require(\"axios\");\n\
                    const { Client: Mcp } = require(\"@modelcontextprotocol/sdk/client\");\n");
        assert_eq!(
            f.imports,
            [
                "openai",
                "@opentelemetry/api",
                "@anthropic-ai/sdk",
                "./side-effect.js",
                "axios",
                "@modelcontextprotocol/sdk/client"
            ]
        );
        let bound: Vec<(&str, &str, &str)> = f
            .bindings
            .iter()
            .map(|b| (b.module.as_str(), b.imported.as_str(), b.local.as_str()))
            .collect();
        assert_eq!(
            bound,
            [
                ("openai", "default", "OpenAI"),
                ("@opentelemetry/api", "*", "otel"),
                ("@anthropic-ai/sdk", "Anthropic", "A"),
                ("axios", "default", "axios"),
                ("@modelcontextprotocol/sdk/client", "Client", "Mcp"),
            ]
        );
        // A module specifier is not a value string.
        assert!(f.strings.is_empty(), "{:?}", f.strings);
    }

    #[test]
    fn comments_directives_and_jsdoc_are_not_code() {
        let f = js("\"use strict\";\n\
                    /** Call app.listen(5000) and bind 127.0.0.1. */\n\
                    // new NodeTracerProvider()\n\
                    const x = 1;\n");
        assert!(f.calls.is_empty());
        assert!(f.strings.is_empty(), "{:?}", f.strings);
    }

    #[test]
    fn env_reads_know_their_fallbacks() {
        let f = js("const a = process.env.API_KEY;\n\
                    const b = process.env[\"TOKEN\"];\n\
                    const c = process.env.PORT || 8000;\n\
                    const d = process.env.BASE_URL ?? \"https://api.openai.com/v1\";\n\
                    if (process.env.DEBUG) {}\n\
                    const e = Deno.env.get(\"DENO_KEY\");\n\
                    const { REGION, ZONE = \"z1\" } = process.env;\n");
        assert_eq!(
            reads(&f),
            [
                ("API_KEY", false),
                ("TOKEN", false),
                ("PORT", true),
                ("BASE_URL", true),
                ("DEBUG", true),
                ("DENO_KEY", false),
                ("REGION", false),
                ("ZONE", true),
            ]
        );
        assert_eq!(f.env_defaults, ["https://api.openai.com/v1", "z1"]);
    }

    /// TypeScript's wrappers do not hide a read or its fallback.
    #[test]
    fn typescript_wrappers_are_looked_through() {
        let f = ts("const a = process.env.KEY!;\n\
                    const b = (process.env.OTHER as string) ?? \"x\";\n\
                    const port = 3000 as number;\n");
        assert_eq!(reads(&f), [("KEY", false), ("OTHER", true)]);
        let port = f.declarations.iter().find(|d| d.name == "port").unwrap();
        assert_eq!(port.value, Literal::Int(3000));
    }

    #[test]
    fn agent_cards_are_found_by_type_or_shape() {
        let typed = ts("const card: AgentCard = { ...base };\n");
        assert_eq!(typed.agent_cards.len(), 1);
        let fetched = ts("const card: AgentCard = await res.json();\n");
        assert!(fetched.agent_cards.is_empty());
        let shaped = js(
            "const card = {\n  name: \"echo\",\n  protocolVersion: \"0.3.0\",\n  skills: [],\n};\n",
        );
        assert_eq!(shaped.agent_cards.len(), 1);
        assert_eq!(shaped.agent_cards[0].line, 1);
        let config = js("const config = { name: \"x\", skills: [] };\n");
        assert!(config.agent_cards.is_empty());
    }

    #[test]
    fn template_strings_give_their_value_or_their_literal_prefix() {
        let f = js(
            "const a = `http://peer:8000/mcp`;\nconst b = `/data/${id}.json`;\nconst c = `${base}/x`;\n",
        );
        assert_eq!(values(&f.strings), ["http://peer:8000/mcp", "/data/"]);
    }

    #[test]
    fn new_url_reads_as_its_address() {
        let f = js("new StreamableHTTPClientTransport(new URL(\"http://tools:9000/mcp\"));\n");
        let transport = f
            .calls
            .iter()
            .find(|c| c.callee_tail() == "StreamableHTTPClientTransport")
            .unwrap();
        assert_eq!(
            transport.positional[0].as_str(),
            Some("http://tools:9000/mcp")
        );
    }

    #[test]
    fn module_containers_and_handler_writes_are_collected() {
        let f = js("const sessions = new Map();\n\
                    const history = [];\n\
                    const cache = {};\n\
                    const config = { a: 1 };\n\
                    app.post(\"/\", (req, res) => {\n\
                    \x20 sessions.set(req.id, req.body);\n\
                    \x20 history.push(req.body);\n\
                    \x20 cache[req.id] = 1;\n\
                    \x20 const local = [];\n\
                    \x20 local.push(1);\n\
                    });\n");
        assert_eq!(
            values(&f.module_containers),
            ["sessions", "history", "cache"]
        );
        assert_eq!(
            values(&f.function_writes),
            ["sessions", "history", "cache", "local"]
        );
        assert_eq!(f.function_writes[0].at.line, 6);
    }

    /// Filling a container at load time is setup, not per-request state.
    #[test]
    fn writes_at_load_time_are_not_handler_writes() {
        let f =
            js("const REG = new Map();\nREG.set(\"a\", 1);\nclass C { x = REG.set(\"b\", 2); }\n");
        assert!(f.function_writes.is_empty(), "{:?}", f.function_writes);
    }

    #[test]
    fn a_traceparent_key_is_noticed() {
        assert!(js("fetch(u, { headers: { traceparent: tp } });\n").sets_traceparent);
        assert!(!js("fetch(u, { headers: { accept: \"x\" } });\n").sets_traceparent);
    }

    #[test]
    fn broken_source_is_flagged_and_still_read() {
        let f = js("import express from \"express\";\nfunction broken( {\napp.listen(3000);\n");
        assert!(!f.parse_ok);
        assert_eq!(f.imports, ["express"]);
    }

    #[test]
    fn tsx_parses_with_its_own_grammar() {
        let f = parse(
            "App.tsx",
            "const x = <div>{fetch(\"/api\")}</div>;\n",
            Dialect::Tsx,
        )
        .unwrap();
        assert!(f.parse_ok);
        assert_eq!(f.calls[0].callee, "fetch");
    }

    /// The walk must survive any nesting a file chooses (see the Python
    /// reader's regression for the crash this prevents).
    #[test]
    fn deep_nesting_does_not_exhaust_the_stack() {
        const DEPTH: usize = 8_000;
        for source in [
            format!("x = {}1{};\n", "(".repeat(DEPTH), ")".repeat(DEPTH)),
            format!("x = {}1{};\n", "f(".repeat(DEPTH), ")".repeat(DEPTH)),
            format!("x = a{}.run();\n", ".b".repeat(DEPTH)),
            format!("x = {}{};\n", "{a:".repeat(DEPTH), "}".repeat(DEPTH)),
            format!("x = {}1{};\n", "[".repeat(DEPTH), "]".repeat(DEPTH)),
        ] {
            assert!(parse("index.js", &source, Dialect::JavaScript).is_some());
        }
    }
}
