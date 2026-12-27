//! What the arguments of a Rust macro use: the calls among them, and the constants,
//! variants and functions used as values.
//! The grammar gives them as plain tokens, since each macro has a syntax of its own; only
//! what reads the same in nearly every macro is taken.

use std::collections::HashSet;

use tree_sitter::Node;

use crate::extract::{Ref, RefKind, ValueUse, last_segment, skip_turbofish};

/// Macros whose arguments are code to be generated or text, not code run here.
const NOT_CODE: &[&str] = &[
    "quote",
    "quote_spanned",
    "parse_quote",
    "parse_quote_spanned",
    "stringify",
    "macro_rules",
];

/// Macros whose second argument is a pattern.
const MATCHING: &[&str] = &["matches", "assert_matches", "debug_assert_matches"];

/// Words before a name that declare it.
const DECLARING: &[&str] = &[
    "fn", "struct", "enum", "union", "trait", "type", "mod", "macro",
];

/// Words that are not names, though a macro may have them before a `(`.
const KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "dyn", "else", "extern", "for", "if",
    "impl", "in", "let", "loop", "match", "move", "mut", "pub", "ref", "return", "static",
    "unsafe", "use", "where", "while", "yield",
];

#[derive(Debug, Default)]
pub(crate) struct MacroUses {
    pub calls: Vec<Ref>,
    pub values: Vec<ValueUse>,
}

/// Adds to `out` what the arguments of `invocation`, a `macro_invocation`, use.
pub(crate) fn read_arguments(invocation: Node, source: &[u8], out: &mut MacroUses) {
    let name = invocation.child_by_field_name("macro");
    let name = name.map_or("", |n| n.utf8_text(source).unwrap_or(""));
    let mut cursor = invocation.walk();
    let mut children = invocation.children(&mut cursor);
    let Some(arguments) = children.find(|c| c.kind() == "token_tree") else {
        return;
    };
    let mut reader = Reader {
        source,
        bound: HashSet::new(),
        uses: MacroUses::default(),
    };
    reader.read_macro(name, arguments);
    let bound = reader.bound;
    let is_bound = |name: &str| bound.contains(name);
    let calls = reader.uses.calls.into_iter();
    out.calls
        .extend(calls.filter(|c| c.qualifier.is_some() || !is_bound(&c.name)));
    let values = reader.uses.values.into_iter();
    out.values
        .extend(values.filter(|v| v.path.len() > 1 || !is_bound(&v.path[0])));
}

struct Reader<'s> {
    source: &'s [u8],
    /// The names bound among the tokens, by `let`, a closure, a pattern or a parameter:
    /// where each is in scope is not known.
    bound: HashSet<&'s str>,
    uses: MacroUses,
}

/// How the tokens being read are written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Syntax {
    Code,
    /// The arguments of `matches!`: the second is a pattern, up to its `if`.
    Matching,
    Pattern,
    /// The parameters of a function.
    Parameters,
}

/// A token among those of its group. The siblings of a `Node` are looked for from the first.
#[derive(Clone, Copy)]
struct Token<'a, 't> {
    all: &'a [Node<'t>],
    at: usize,
}

impl<'t> std::ops::Deref for Token<'_, 't> {
    type Target = Node<'t>;

    fn deref(&self) -> &Node<'t> {
        &self.all[self.at]
    }
}

impl Token<'_, '_> {
    fn before(self) -> Option<Self> {
        let at = self.at.checked_sub(1)?;
        Some(Token { at, ..self })
    }

    fn after(self) -> Option<Self> {
        let at = self.at + 1;
        (at < self.all.len()).then_some(Token { at, ..self })
    }
}

/// The token after the `::<…>` starting at `token`, or `token` itself when none does.
fn after_turbofish<'a, 't>(token: Option<Token<'a, 't>>) -> Option<Token<'a, 't>> {
    let first = token?;
    let is_open = first.after().is_some_and(|t| t.kind() == "<");
    if first.kind() != "::" || !is_open {
        return token;
    }
    let end = skip_turbofish(Some(*first))?.id();
    std::iter::successors(Some(first), |t| t.after()).find(|t| t.id() == end)
}

impl<'s> Reader<'s> {
    fn read_macro(&mut self, name: &str, arguments: Node) {
        let name = name.rsplit("::").next().unwrap_or(name).trim();
        if NOT_CODE.contains(&name) {
            return;
        }
        let syntax = if MATCHING.contains(&name) {
            Syntax::Matching
        } else {
            Syntax::Code
        };
        self.read(arguments, syntax);
    }

    fn text(&self, node: Node) -> &'s str {
        node.utf8_text(self.source).unwrap_or("")
    }

    /// Whether `token` is the group of tokens opened by `open`.
    fn is_group(&self, token: Option<Token>, open: u8) -> bool {
        token.is_some_and(|t| t.kind() == "token_tree" && self.source[t.start_byte()] == open)
    }

    fn is_token(&self, token: Option<Token>, text: &str) -> bool {
        token.is_some_and(|t| t.kind() != "token_tree" && self.text(*t) == text)
    }

    fn is_name(&self, token: Token) -> bool {
        matches!(token.kind(), "identifier" | "self" | "super" | "crate")
            && !KEYWORDS.contains(&self.text(*token))
    }

    fn read(&mut self, tokens: Node, syntax: Syntax) {
        let mut cursor = tokens.walk();
        let tokens: Vec<Node> = tokens.children(&mut cursor).collect();
        let mut commas = 0;
        // Only in the arguments of `matches!`.
        let mut has_guard = false;
        let mut in_let = false;
        let mut in_closure = false;
        let mut in_use = false;
        // From a `fn` to its parameters: how many `<` are open.
        let mut in_signature = None;
        for at in 0..tokens.len() {
            let token = Token { all: &tokens, at };
            let (before, after) = (token.before(), token.after());
            let is_pattern = syntax == Syntax::Pattern
                || (syntax == Syntax::Matching && commas == 1 && !has_guard);
            match token.kind() {
                "token_tree" => {}
                _ => match self.text(*token) {
                    "," => (commas, in_use) = (commas + 1, false),
                    "if" => has_guard |= commas == 1,
                    "let" | "for" => in_let = true,
                    ";" => (in_let, in_use, in_signature) = (false, false, None),
                    "=" | "in" => in_let = false,
                    "|" if in_closure => in_closure = false,
                    "|" if !is_pattern && !self.ends_a_value(before) => in_closure = true,
                    // `impl Trait + use<'a>` declares no name.
                    "use" => in_use = !self.is_token(after, "<"),
                    "fn" => in_signature = Some(0),
                    "<" => in_signature = in_signature.map(|open| open + 1),
                    ">" => in_signature = in_signature.map(|open| open - 1),
                    ">>" => in_signature = in_signature.map(|open| open - 2),
                    _ => {}
                },
            }
            // Naming something in a `use` is no use of it.
            if in_use {
                continue;
            }
            if token.kind() == "token_tree" {
                if self.is_token(before, "#")
                    || (self.is_token(before, "!") && self.is_attribute(before))
                {
                    continue;
                }
                if let Some(name) = self.macro_called(before) {
                    self.read_macro(name, *token);
                    continue;
                }
                let is_arm = self.is_token(after, "=>") || self.is_guarded_arm(after);
                let inner = if in_signature.take_if(|open| *open == 0).is_some() {
                    Syntax::Parameters
                } else if is_pattern || is_arm || in_let || in_closure {
                    Syntax::Pattern
                } else {
                    Syntax::Code
                };
                self.read(*token, inner);
                continue;
            }
            if !self.is_name(token) || self.is_token(after, "!") {
                continue;
            }
            let is_binding = is_pattern || in_let || in_closure || self.is_token(after, "=>");
            let is_parameter = syntax == Syntax::Parameters && self.is_token(after, ":");
            let name = self.text(*token);
            if (is_binding || is_parameter)
                && !self.is_token(after, "::")
                && !self.is_token(before, "::")
                && !name.starts_with(char::is_uppercase)
            {
                self.bound.insert(name);
                continue;
            }
            let is_called = !is_binding || (is_pattern && has_guard);
            self.read_name(token, is_called);
        }
    }

    /// Whether what ends with `token` is a value: then a `|` after it is an operator.
    fn ends_a_value(&self, token: Option<Token>) -> bool {
        token.is_some_and(|t| {
            t.kind() == "token_tree" || t.kind().ends_with("literal") || self.is_name(t)
        })
    }

    /// Whether the `!` is that of `#![…]`.
    fn is_attribute(&self, bang: Option<Token>) -> bool {
        self.is_token(bang.and_then(|b| b.before()), "#")
    }

    /// The name of the macro that the `!` before its arguments is of.
    fn macro_called(&self, bang: Option<Token>) -> Option<&'s str> {
        let bang = bang.filter(|&b| self.is_token(Some(b), "!"))?;
        let name = bang.before().filter(|&n| self.is_name(n))?;
        Some(self.text(*name))
    }

    /// Whether `if … =>` starts at `token`: the guard of a match arm.
    fn is_guarded_arm(&self, token: Option<Token>) -> bool {
        self.is_token(token, "if")
            && std::iter::successors(token, |t| t.after())
                .take_while(|&t| !self.is_token(Some(t), ",") && !self.is_group(Some(t), b'{'))
                .any(|t| self.text(*t) == "=>")
    }

    /// Reads the use of a name starting at `token`; as a call only if `may_be_called`.
    fn read_name(&mut self, token: Token, may_be_called: bool) {
        let before = token.before();
        if before.is_some_and(|b| DECLARING.contains(&self.text(*b))) {
            return;
        }
        if self.is_token(before, ".") {
            if may_be_called && self.is_group(after_turbofish(token.after()), b'(') {
                self.read_method(token);
            }
            return;
        }
        // Part of a path read from its start, or of one without a name there: `$crate::f`; a
        // lifetime.
        if ["::", "$", "'"].iter().any(|t| self.is_token(before, t)) {
            return;
        }
        let mut path = vec![self.text(*token)];
        let (mut last, mut after) = (token, token.after());
        while self.is_token(after, "::") {
            let next = after.and_then(|a| a.after());
            match next.filter(|&n| self.is_name(n)) {
                Some(name) => {
                    path.push(self.text(*name));
                    (last, after) = (name, name.after());
                }
                None if self.is_token(next, "<") => after = after_turbofish(after),
                None => return,
            }
        }
        let is_called = self.is_group(after, b'(');
        // `x: 1` and `x = 1` name a field or an argument, `f(a) => …` a pattern.
        let is_declared = [":", "=", "!"].iter().any(|t| self.is_token(after, t));
        if is_declared {
            return;
        }
        // Before a `{`, a word of the syntax of the macro.
        let name = path[path.len() - 1];
        let is_function = !is_called && !self.is_group(after, b'{');
        if is_function || name.starts_with(char::is_uppercase) {
            let path = path.iter().map(|name| name.to_string()).collect();
            self.uses.values.push(ValueUse {
                in_macro: true,
                is_called,
                ..ValueUse::new(path, *token)
            });
        }
        let is_arm = || {
            let after = after.and_then(|a| a.after());
            ["=>", "="].iter().any(|t| self.is_token(after, t)) || self.is_guarded_arm(after)
        };
        if is_called && may_be_called && !is_arm() {
            let before = &self.source[token.start_byte()..last.start_byte()];
            let before = std::str::from_utf8(before).unwrap_or("");
            let before = before.trim_end().trim_end_matches("::");
            let qualifier = (path.len() > 1).then(|| before.to_string());
            self.add_call(*last, *token, qualifier, true);
        }
    }

    /// Reads the call of the method `name`, after a `.`.
    fn read_method(&mut self, name: Token) {
        let Some(dot) = name.before() else {
            return;
        };
        let Some(start) = self.receiver_start(dot) else {
            return;
        };
        let receiver = &self.source[start.start_byte()..dot.start_byte()];
        let receiver = std::str::from_utf8(receiver).unwrap_or("").trim_end();
        self.add_call(*name, start, Some(receiver.to_string()), false);
    }

    /// Where the value before `dot` starts; `None` for a literal, which has no method of the
    /// repository.
    fn receiver_start<'t>(&self, dot: Token<'_, 't>) -> Option<Node<'t>> {
        let mut start = None;
        let mut token = dot.before();
        while let Some(part) = token {
            let is_postfix = part.kind() == "token_tree" || self.text(*part) == "?";
            // The number in `pair.0`.
            let is_field = part.kind() == "integer_literal" && self.is_token(part.before(), ".");
            if !is_postfix && !is_field && !self.is_name(part) && self.text(*part) != "await" {
                break;
            }
            start = Some(*part);
            token = part.before();
            if is_postfix {
                continue;
            }
            if !self.is_token(token, ".") && !self.is_token(token, "::") {
                break;
            }
            token = token.and_then(|t| t.before());
        }
        start
    }

    /// Adds the call of `name`, in an expression starting at `start`.
    fn add_call(&mut self, name: Node, start: Node, qualifier: Option<String>, is_static: bool) {
        self.uses.calls.push(Ref {
            kind: RefKind::Call,
            name: self.text(name).to_string(),
            is_static: is_static && qualifier.is_some(),
            qualifier: qualifier.as_deref().map(last_segment),
            qualifier_path: qualifier,
            byte: start.start_byte(),
            line: name.start_position().row as u32 + 1,
            local_root: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::parse;
    use crate::lang::Lang;

    /// The calls (`path::name()`, `receiver.name()`) and the values in `m!(tokens)`.
    fn uses_in(macro_name: &str, tokens: &str) -> (Vec<String>, Vec<String>) {
        let source = format!("fn f() {{ {macro_name}!({tokens}); }}");
        let tree = parse("x.rs", Lang::Rust, source.as_bytes()).unwrap();
        let body = tree.root_node().child(0).unwrap();
        let body = body.child_by_field_name("body").unwrap();
        let invocation = body.named_child(0).unwrap().named_child(0).unwrap();
        let mut uses = MacroUses::default();
        read_arguments(invocation, source.as_bytes(), &mut uses);
        let calls = uses.calls.iter().map(|c| {
            let separator = if c.is_static { "::" } else { "." };
            let before = c.qualifier_path.as_ref();
            let before = before.map_or(String::new(), |q| format!("{q}{separator}"));
            format!("{before}{}", c.name)
        });
        let values = uses.values.iter().map(|v| v.path.join("::"));
        (calls.collect(), values.collect())
    }

    #[test]
    fn calls_are_read_among_the_tokens() {
        for (tokens, calls) in [
            ("\"{}\", inner()", vec!["inner"]),
            ("inner(), 1", vec!["inner"]),
            (
                "m::inner(a), crate::m::far()",
                vec!["m::inner", "crate::m::far"],
            ),
            (
                "Vec::<u8>::new(), far::<u8>(1)",
                vec!["Vec::<u8>::new", "far"],
            ),
            ("s.pick(1), s.a.pick::<u8>()", vec!["s.pick", "s.a.pick"]),
            ("s.a(b()).c()", vec!["s.a", "b", "s.a(b()).c"]),
            ("!a() && x == b()?.c()", vec!["a", "b", "b()?.c"]),
            ("if a() { b() } else { c(d()) }", vec!["a", "b", "c", "d"]),
            ("vec![a()], format!(\"{}\", b())", vec!["a", "b"]),
            ("x = g(), S { x: h() }", vec!["g", "h"]),
            (
                "self.b(), Self::c(), s.0.d()",
                vec!["self.b", "Self::c", "s.0.d"],
            ),
            // Not calls: strings, macros, declarations, patterns, names bound there.
            ("\"inner()\", 'a', r#\"far()\"#", vec![]),
            ("inner![1], inner!(2), inner != (1)", vec![]),
            ("fn far(x: u8) { x(); near() }", vec!["near"]),
            ("fn far<T>(x: T) { x() }", vec![]),
            (
                "fn far<T, S>(a: T, x: S) -> (T, S) { x(near()) }",
                vec!["near"],
            ),
            (
                "fn far<F: Fn(u8) -> Vec<Vec<T>>, const N: usize = 1>(x: F) { x() }",
                vec!["Fn"],
            ),
            ("pub use far(); near()", vec!["near"]),
            ("struct Far(u8); pub(crate) enum E {}", vec![]),
            ("#[inner(a)] x, #![far(b)]", vec![]),
            ("let f = g(); f()", vec!["g"]),
            ("|f| f(1), move |f, (g, h)| g(h())", vec![]),
            ("a | b(), c() | d()", vec!["b", "c", "d"]),
            ("match x { Some(f) => f(), A(g) if g() => h() }", vec!["h"]),
            ("v = rx.recv() => { far() }", vec!["rx.recv", "far"]),
            ("$crate::far(), <T as U>::far()", vec![]),
            ("quote!(far()), 1.max(2), \"\".far()", vec![]),
        ] {
            assert_eq!(uses_in("m", tokens).0, calls, "{tokens}");
        }
        assert_eq!(uses_in("quote", "far()"), (vec![], vec![]));
    }

    #[test]
    fn the_pattern_of_matches_has_no_calls() {
        for name in MATCHING {
            let (calls, values) = uses_in(name, "k(), Kind::B(x) | A if ok(x)");
            assert_eq!(calls, ["k", "ok"]);
            assert_eq!(values, ["Kind::B", "A"]);
        }
    }

    #[test]
    fn names_that_are_not_called_are_values() {
        for (tokens, values) in [
            ("n < MAX, limits::MAX", vec!["n", "MAX", "limits::MAX"]),
            ("xs.map(far), k = m::far", vec!["xs", "far", "m::far"]),
            ("|far| g(far), 1.far, far(1)", vec![]),
            ("far { a: b }, far: 1, far!(), fn far(n: u8)", vec!["b"]),
            ("Kind::B(1), Kind::C { x: 1 }", vec!["Kind::B", "Kind::C"]),
            ("static MAX: u8 = LOW; A = 1", vec!["LOW"]),
            ("pub use m::MAX; use m::{far, B as C}; TOP", vec!["TOP"]),
            ("fn f() -> impl I + use<'a> { TOP }", vec!["I", "TOP"]),
            ("fn f<'a, 'b>(far: &'a u8) { g(far) }", vec![]),
            ("\"MAX\", MAX!()", vec![]),
            ("struct S(u8); enum E {}", vec![]),
        ] {
            assert_eq!(uses_in("m", tokens).1, values, "{tokens}");
        }
    }
}
