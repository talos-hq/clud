//! Words the bash grammar splits in two (#3724).
//!
//! After the first expansion in a word, `tree-sitter-bash` reads `$m/q` as a
//! bare `$` followed by a separate word `m/q`, so `$S/$m/q` arrives as the
//! touching nodes `$S/$` and `m/q`. Bash sees one word. The pieces are joined
//! here, and the joined word is a literal only when every variable in it is
//! proven: settled on every path to this point (see [`Env::settled`]), and
//! not split or globbed when it is unquoted.

use tree_sitter::Node;

use super::bash::{unescape_bare, Walker};
use super::env::Env;
use super::words::{Ctx, Parts};
use super::{paths, UnknownReason, Value};

/// Builtins that can reassign a variable this evaluator cannot name.
const REASSIGNING: &[&str] = &[
    ".",
    "source",
    "eval",
    "read",
    "mapfile",
    "readarray",
    "getopts",
    "let",
    "builtin",
    "declare",
    "typeset",
    "local",
];

/// Builtins whose effect reaches every later command.
const STICKY: &[&str] = &["trap", "alias", "shopt", "enable"];

/// How many nodes from the start of `nodes` form one shell word.
pub(super) fn word_run(nodes: &[Node<'_>], src: &str) -> usize {
    1 + nodes
        .windows(2)
        .take_while(|pair| {
            pair[0].end_byte() == pair[1].start_byte()
                && ends_in_bare_dollar(pair[0])
                && variable_name_len(&src[pair[1].byte_range()]) > 0
        })
        .count()
}

fn ends_in_bare_dollar(node: Node<'_>) -> bool {
    let mut node = node;
    while let Some(last) = node
        .child_count()
        .checked_sub(1)
        .and_then(|index| node.children(&mut node.walk()).nth(index))
    {
        node = last;
    }
    node.kind() == "$"
}

/// Length of the variable name `text` starts with; 0 when it has none.
fn variable_name_len(text: &str) -> usize {
    if text.starts_with(|ch: char| ch.is_ascii_digit()) {
        return 0;
    }
    text.find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .unwrap_or(text.len())
}

/// Every node in the subtree of `node`, `node` included.
fn descendants(node: Node<'_>) -> Vec<Node<'_>> {
    let mut found = vec![node];
    let mut at = 0;
    while let Some(&node) = found.get(at) {
        found.extend(node.children(&mut node.walk()));
        at += 1;
    }
    found
}

/// Whether an unquoted value reaches the command as the one word it is.
fn stays_one_word(value: &Value, env: &Env) -> bool {
    !env.redefines_word_splitting()
        && value.as_literal().is_some_and(|text| {
            !text.contains(|ch: char| ch.is_whitespace() || "*?[\\".contains(ch))
        })
}

/// Forget what a command that just ran may have reassigned.
pub(super) fn unsettle_after(words: &[Value], env: &mut Env) {
    let words = super::words::strip_wrappers(words);
    let Some(program) = words.first().and_then(Value::as_literal) else {
        env.unsettle_all();
        return;
    };
    // `.` has no file stem, so the spelled word is compared as well.
    let name = paths::program_name(program);
    let is = |names: &[&str]| names.iter().any(|item| *item == program || *item == name);
    let printf_assigns = name == "printf"
        && words
            .get(1)
            .is_some_and(|word| word.as_literal().is_none_or(|text| text.starts_with("-v")));
    if is(STICKY) {
        env.make_volatile();
    } else if is(REASSIGNING) || printf_assigns {
        env.unsettle_all();
    }
}

impl Walker<'_, '_> {
    /// Before a loop body is walked: anything the body assigns may already
    /// hold the value of an earlier iteration.
    pub(super) fn unsettle_loop_body(&self, body: Node<'_>, env: &mut Env) {
        for node in descendants(body) {
            match node.kind() {
                "variable_assignment" => {
                    if let Some(name) = node.child_by_field_name("name") {
                        env.unsettle(self.text(name));
                    }
                }
                "for_statement" => {
                    if let Some(name) = node.child_by_field_name("variable") {
                        env.unsettle(self.text(name));
                    }
                }
                "function_definition" => env.make_volatile(),
                "command_name" => {
                    let program = self.text(node);
                    if STICKY.contains(&program) {
                        env.make_volatile();
                    } else if REASSIGNING.contains(&program)
                        || program == "printf"
                        || program.contains(['$', '`', '\\', '"', '\''])
                    {
                        env.unsettle_all();
                    }
                }
                _ => {}
            }
        }
    }

    /// Evaluate the touching nodes `run` (see [`word_run`]) as one word.
    pub(super) fn rejoined(&mut self, run: &[Node<'_>], env: &mut Env, ctx: Ctx) -> Value {
        let mut parts = Parts::default();
        let mut after_dollar = false;
        let mut first = true;
        for node in run {
            let pieces: Vec<Node<'_>> = if node.kind() == "concatenation" {
                node.children(&mut node.walk()).collect()
            } else {
                vec![*node]
            };
            for piece in pieces {
                let text = self.text(piece);
                if after_dollar {
                    after_dollar = false;
                    self.push_named(piece, &mut parts, env);
                } else if piece.kind() == "$" {
                    after_dollar = true;
                } else if piece.kind() == "word" && !first {
                    parts.push_text(&unescape_bare(text));
                } else {
                    let value = self.eval(piece, env, ctx);
                    parts.push(&self.proven(piece, value, env));
                }
                first = false;
            }
        }
        if after_dollar {
            parts.push(&Value::unknown("$", UnknownReason::Unsupported));
        }
        parts.finish()
    }

    /// `m/q` after a bare `$`: the variable `m`, then the text `/q`.
    fn push_named(&self, piece: Node<'_>, parts: &mut Parts, env: &Env) {
        let text = self.text(piece);
        let len = variable_name_len(text);
        if piece.kind() != "word" || len == 0 {
            parts.push(&Value::unknown(
                format!("${text}"),
                UnknownReason::Unsupported,
            ));
            return;
        }
        let (name, rest) = text.split_at(len);
        let raw = format!("${name}");
        let value = super::bash::lookup(name, &raw, env);
        let value =
            if value.is_unknown() || (self.settled(name, env) && stays_one_word(&value, env)) {
                value
            } else {
                Value::unknown(raw, UnknownReason::RuntimeValue)
            };
        parts.push(&value);
        parts.push_text(&unescape_bare(rest));
    }

    /// `value` if every variable `piece` reads is proven; otherwise unknown.
    fn proven(&self, piece: Node<'_>, value: Value, env: &Env) -> Value {
        if value.is_unknown() {
            return value;
        }
        let settled = descendants(piece)
            .into_iter()
            .filter(|node| node.kind() == "variable_name")
            .all(|node| self.settled(self.text(node), env));
        let unquoted = matches!(piece.kind(), "simple_expansion" | "expansion");
        if settled && (!unquoted || stays_one_word(&value, env)) {
            value
        } else {
            Value::unknown(self.text(piece), UnknownReason::RuntimeValue)
        }
    }

    fn settled(&self, name: &str, env: &Env) -> bool {
        !self.out.has_error && !self.out.depth_capped && env.settled(name)
    }
}
