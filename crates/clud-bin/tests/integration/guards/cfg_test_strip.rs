//! Brace- and item-aware stripping of `#[cfg(test)]` items for source guards
//! (ported from `soldr#5500` for clud #3553).
//!
//! Naive `body.find("#[cfg(test)]")` or `text.split("#[cfg(test)]")` truncates
//! the entire remainder of a source file whenever a file has an early
//! `#[cfg(test)] use ...;` or `#[cfg(test)] fn helper() { ... }`, blinding
//! guards to all production code that follows.
//!
//! [`strip_cfg_test_items`] lexes Rust comments, strings, raw strings, char
//! literals, and balanced delimiters so it removes *only* each item annotated
//! with `#[cfg(test)]` (or `#[cfg(all(..., test, ...))]`), replacing stripped
//! spans with the exact same number of newlines so 1-based line numbers of all
//! surviving production lines remain unchanged.

/// Returns `source` with every `#[cfg(test)]` (and `#[cfg(all(..., test, ...))]`)
/// annotated item removed while preserving all surrounding production code and
/// 1-based line numbers.
pub(crate) fn strip_cfg_test_items(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut scanner = Scanner::new(source);
    let mut prev_is_ident = false;

    while let Some(byte) = scanner.peek() {
        let step_start = scanner.pos;
        if scanner.skip_non_code_step(prev_is_ident) {
            out.push_str(&source[step_start..scanner.pos]);
            prev_is_ident = false;
            continue;
        }

        if byte == b'#' {
            if let Some(inner) = scanner.try_skip_outer_attr() {
                if is_cfg_test_attr(inner) {
                    scanner.skip_item_after_cfg_test();
                    push_preserved_newlines(&mut out, &source[step_start..scanner.pos]);
                } else {
                    out.push_str(&source[step_start..scanner.pos]);
                }
                prev_is_ident = false;
                continue;
            }
        }

        let ch = source[scanner.pos..].chars().next().unwrap();
        out.push(ch);
        scanner.pos += ch.len_utf8();
        prev_is_ident = is_ident_continue_char(ch);
    }

    out
}

fn push_preserved_newlines(out: &mut String, stripped: &str) {
    for byte in stripped.bytes() {
        if byte == b'\n' {
            out.push('\n');
        }
    }
}

fn is_ident_start_byte(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_ident_continue_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_ident_continue_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

enum ItemKind {
    SemicolonOnly,
    BlockOrSemicolon,
    IfExpr,
    ControlBlock,
    DirectBlock,
    Other,
}

struct Scanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn skip_non_code_step(&mut self, prev_is_ident: bool) -> bool {
        match self.peek() {
            Some(b'/') if self.peek_at(1) == Some(b'/') => {
                self.skip_line_comment();
                true
            }
            Some(b'/') if self.peek_at(1) == Some(b'*') => {
                self.skip_block_comment();
                true
            }
            Some(b'"') => {
                self.skip_string_literal();
                true
            }
            Some(b'r' | b'b' | b'c') if !prev_is_ident => self.try_skip_prefixed_literal(),
            Some(b'\'') => self.try_skip_char_literal(),
            _ => false,
        }
    }

    fn skip_line_comment(&mut self) {
        self.pos += 2;
        while let Some(byte) = self.peek() {
            if byte == b'\n' {
                break;
            }
            self.pos += 1;
        }
    }

    fn skip_block_comment(&mut self) {
        self.pos += 2;
        let mut depth = 1usize;
        while self.pos < self.bytes.len() && depth > 0 {
            if self.peek() == Some(b'/') && self.peek_at(1) == Some(b'*') {
                depth += 1;
                self.pos += 2;
            } else if self.peek() == Some(b'*') && self.peek_at(1) == Some(b'/') {
                depth -= 1;
                self.pos += 2;
            } else {
                self.pos += 1;
            }
        }
    }

    fn skip_string_literal(&mut self) {
        self.pos += 1;
        while let Some(byte) = self.peek() {
            self.pos += 1;
            if byte == b'\\' {
                if self.pos < self.bytes.len() {
                    self.pos += 1;
                }
            } else if byte == b'"' {
                break;
            }
        }
    }

    fn try_skip_prefixed_literal(&mut self) -> bool {
        match self.peek() {
            Some(b'r') => self.try_skip_raw_string(1),
            Some(b'b' | b'c') if self.peek_at(1) == Some(b'"') => {
                self.pos += 1;
                self.skip_string_literal();
                true
            }
            Some(b'b' | b'c') if self.peek_at(1) == Some(b'r') => self.try_skip_raw_string(2),
            Some(b'b') if self.peek_at(1) == Some(b'\'') => {
                let saved = self.pos;
                self.pos += 1;
                if self.try_skip_char_literal() {
                    true
                } else {
                    self.pos = saved;
                    false
                }
            }
            _ => false,
        }
    }

    fn try_skip_raw_string(&mut self, prefix_len: usize) -> bool {
        let mut scan = self.pos + prefix_len;
        let mut hashes = 0usize;
        while self.bytes.get(scan) == Some(&b'#') {
            hashes += 1;
            scan += 1;
        }
        if self.bytes.get(scan) != Some(&b'"') {
            return false;
        }
        scan += 1;
        while scan < self.bytes.len() {
            if self.bytes[scan] == b'"' {
                let mut matched = 0usize;
                while matched < hashes && self.bytes.get(scan + 1 + matched) == Some(&b'#') {
                    matched += 1;
                }
                if matched == hashes {
                    self.pos = scan + 1 + hashes;
                    return true;
                }
            }
            scan += 1;
        }
        self.pos = self.bytes.len();
        true
    }

    fn try_skip_char_literal(&mut self) -> bool {
        let after_quote = self.pos + 1;
        let Some(&first) = self.bytes.get(after_quote) else {
            return false;
        };
        if first == b'\\' {
            let mut scan = after_quote + 2;
            while let Some(&byte) = self.bytes.get(scan) {
                if byte == b'\'' {
                    self.pos = scan + 1;
                    return true;
                }
                if byte == b'\n' {
                    return false;
                }
                scan += 1;
            }
            return false;
        }
        if first == b'\'' || first == b'\n' {
            return false;
        }
        let Some(ch) = self.src[after_quote..].chars().next() else {
            return false;
        };
        let closing = after_quote + ch.len_utf8();
        if self.bytes.get(closing) == Some(&b'\'') {
            self.pos = closing + 1;
            return true;
        }
        false
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while let Some(byte) = self.peek() {
                if byte.is_ascii_whitespace() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.peek() == Some(b'/') && self.peek_at(1) == Some(b'/') {
                self.skip_line_comment();
            } else if self.peek() == Some(b'/') && self.peek_at(1) == Some(b'*') {
                self.skip_block_comment();
            } else {
                break;
            }
        }
    }

    fn try_skip_outer_attr(&mut self) -> Option<&'a str> {
        let saved = self.pos;
        if self.peek() != Some(b'#') {
            return None;
        }
        self.pos += 1;
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
        if self.peek() != Some(b'[') {
            self.pos = saved;
            return None;
        }
        let open = self.pos;
        self.skip_balanced(b'[', b']');
        let close = self.pos.saturating_sub(1);
        if close > open && self.bytes.get(close) == Some(&b']') {
            Some(&self.src[open + 1..close])
        } else {
            Some(&self.src[open + 1..self.pos])
        }
    }

    fn skip_balanced(&mut self, open: u8, close: u8) {
        if self.peek() != Some(open) {
            return;
        }
        self.pos += 1;
        let mut depth = 1usize;
        let mut prev_is_ident = false;
        while let Some(byte) = self.peek() {
            if self.skip_non_code_step(prev_is_ident) {
                prev_is_ident = false;
                continue;
            }
            self.pos += 1;
            if byte == open {
                depth += 1;
                prev_is_ident = false;
            } else if byte == close {
                depth -= 1;
                prev_is_ident = false;
                if depth == 0 {
                    break;
                }
            } else {
                prev_is_ident = is_ident_continue_byte(byte);
            }
        }
    }

    fn read_ident(&mut self) -> Option<&'a str> {
        let start = self.pos;
        let first = self.peek()?;
        if !is_ident_start_byte(first) {
            return None;
        }
        self.pos += 1;
        while let Some(byte) = self.peek() {
            if is_ident_continue_byte(byte) {
                self.pos += 1;
            } else {
                break;
            }
        }
        Some(&self.src[start..self.pos])
    }

    fn peek_ident(&mut self) -> Option<&'a str> {
        let saved = self.pos;
        let ident = self.read_ident();
        self.pos = saved;
        ident
    }

    fn skip_visibility(&mut self) {
        self.skip_ws_and_comments();
        let saved = self.pos;
        if self.read_ident() == Some("pub") {
            self.skip_ws_and_comments();
            if self.peek() == Some(b'(') {
                self.skip_balanced(b'(', b')');
            }
        } else {
            self.pos = saved;
        }
    }

    fn classify_item(&mut self) -> ItemKind {
        self.skip_ws_and_comments();
        if self.peek() == Some(b'{') {
            return ItemKind::DirectBlock;
        }
        let saved = self.pos;
        let Some(keyword) = self.read_ident() else {
            self.pos = saved;
            return ItemKind::Other;
        };
        match keyword {
            "use" | "static" | "type" | "let" => ItemKind::SemicolonOnly,
            "const" => {
                self.skip_ws_and_comments();
                if matches!(self.peek_ident(), Some("fn" | "unsafe" | "extern")) {
                    ItemKind::BlockOrSemicolon
                } else {
                    ItemKind::SemicolonOnly
                }
            }
            "fn" | "mod" | "struct" | "enum" | "union" | "trait" | "impl" | "extern"
            | "macro_rules" | "async" | "unsafe" | "default" => ItemKind::BlockOrSemicolon,
            "if" => ItemKind::IfExpr,
            "match" | "for" | "while" | "loop" => ItemKind::ControlBlock,
            _ => {
                self.pos = saved;
                ItemKind::Other
            }
        }
    }

    fn skip_item_after_cfg_test(&mut self) {
        loop {
            self.skip_ws_and_comments();
            if self.try_skip_outer_attr().is_none() {
                break;
            }
        }
        self.skip_visibility();
        match self.classify_item() {
            ItemKind::SemicolonOnly => self.skip_to_semicolon(),
            ItemKind::BlockOrSemicolon | ItemKind::ControlBlock => self.skip_block_or_semicolon(),
            ItemKind::DirectBlock => self.skip_balanced(b'{', b'}'),
            ItemKind::IfExpr => self.skip_if_chain(),
            ItemKind::Other => self.skip_other_item(),
        }
    }

    fn skip_to_semicolon(&mut self) {
        let mut prev_is_ident = false;
        while let Some(byte) = self.peek() {
            if self.skip_non_code_step(prev_is_ident) {
                prev_is_ident = false;
                continue;
            }
            match byte {
                b'(' => {
                    self.skip_balanced(b'(', b')');
                    prev_is_ident = false;
                }
                b'[' => {
                    self.skip_balanced(b'[', b']');
                    prev_is_ident = false;
                }
                b'{' => {
                    self.skip_balanced(b'{', b'}');
                    prev_is_ident = false;
                }
                b';' => {
                    self.pos += 1;
                    break;
                }
                _ => {
                    self.pos += 1;
                    prev_is_ident = is_ident_continue_byte(byte);
                }
            }
        }
    }

    fn skip_block_or_semicolon(&mut self) {
        let mut prev_is_ident = false;
        while let Some(byte) = self.peek() {
            if self.skip_non_code_step(prev_is_ident) {
                prev_is_ident = false;
                continue;
            }
            match byte {
                b'(' => {
                    self.skip_balanced(b'(', b')');
                    prev_is_ident = false;
                }
                b'[' => {
                    self.skip_balanced(b'[', b']');
                    prev_is_ident = false;
                }
                b'{' => {
                    self.skip_balanced(b'{', b'}');
                    break;
                }
                b';' => {
                    self.pos += 1;
                    break;
                }
                _ => {
                    self.pos += 1;
                    prev_is_ident = is_ident_continue_byte(byte);
                }
            }
        }
    }

    fn skip_if_chain(&mut self) {
        self.skip_block_or_semicolon();
        loop {
            let saved = self.pos;
            self.skip_ws_and_comments();
            if self.read_ident() != Some("else") {
                self.pos = saved;
                break;
            }
            self.skip_ws_and_comments();
            let after_else = self.pos;
            let is_else_if = self.read_ident() == Some("if");
            if !is_else_if {
                self.pos = after_else;
            }
            self.skip_block_or_semicolon();
            if !is_else_if {
                break;
            }
        }
    }

    fn skip_other_item(&mut self) {
        let mut prev_is_ident = false;
        while let Some(byte) = self.peek() {
            if self.skip_non_code_step(prev_is_ident) {
                prev_is_ident = false;
                continue;
            }
            match byte {
                b'(' => {
                    self.skip_balanced(b'(', b')');
                    prev_is_ident = false;
                }
                b'[' => {
                    self.skip_balanced(b'[', b']');
                    prev_is_ident = false;
                }
                b'{' => {
                    self.skip_balanced(b'{', b'}');
                    self.skip_ws_and_comments();
                    if self.peek() == Some(b',') {
                        self.pos += 1;
                    }
                    break;
                }
                b';' | b',' => {
                    self.pos += 1;
                    break;
                }
                b'}' => break,
                _ => {
                    self.pos += 1;
                    prev_is_ident = is_ident_continue_byte(byte);
                }
            }
        }
    }
}

fn strip_comments_for_attr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut scanner = Scanner::new(text);
    let mut prev_is_ident = false;
    while let Some(byte) = scanner.peek() {
        let start = scanner.pos;
        if byte == b'/' && scanner.peek_at(1) == Some(b'/') {
            scanner.skip_line_comment();
            out.push(' ');
            prev_is_ident = false;
            continue;
        }
        if byte == b'/' && scanner.peek_at(1) == Some(b'*') {
            scanner.skip_block_comment();
            out.push(' ');
            prev_is_ident = false;
            continue;
        }
        if scanner.skip_non_code_step(prev_is_ident) {
            out.push_str(&text[start..scanner.pos]);
            prev_is_ident = false;
            continue;
        }
        let ch = text[scanner.pos..].chars().next().unwrap();
        out.push(ch);
        scanner.pos += ch.len_utf8();
        prev_is_ident = is_ident_continue_char(ch);
    }
    out
}

fn strip_call_parens<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let rest = text.trim().strip_prefix(name)?;
    if rest
        .as_bytes()
        .first()
        .is_some_and(|&b| is_ident_continue_byte(b))
    {
        return None;
    }
    let after_name = rest.trim_start();
    if !after_name.starts_with('(') {
        return None;
    }
    let mut scanner = Scanner::new(after_name);
    scanner.skip_balanced(b'(', b')');
    if !after_name[scanner.pos..].trim().is_empty() {
        return None;
    }
    let close = scanner.pos.checked_sub(1)?;
    if after_name.as_bytes().get(close) != Some(&b')') {
        return None;
    }
    Some(&after_name[1..close])
}

fn split_top_level_commas(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut scanner = Scanner::new(text);
    let mut part_start = 0usize;
    let mut prev_is_ident = false;
    while let Some(byte) = scanner.peek() {
        if scanner.skip_non_code_step(prev_is_ident) {
            prev_is_ident = false;
            continue;
        }
        match byte {
            b'(' => {
                scanner.skip_balanced(b'(', b')');
                prev_is_ident = false;
            }
            b',' => {
                parts.push(&text[part_start..scanner.pos]);
                scanner.pos += 1;
                part_start = scanner.pos;
                prev_is_ident = false;
            }
            _ => {
                scanner.pos += 1;
                prev_is_ident = is_ident_continue_byte(byte);
            }
        }
    }
    parts.push(&text[part_start..]);
    parts
}

fn is_cfg_test_attr(inner: &str) -> bool {
    let cleaned = strip_comments_for_attr(inner);
    strip_call_parens(&cleaned, "cfg").is_some_and(is_test_only_cfg_predicate)
}

fn is_test_only_cfg_predicate(predicate: &str) -> bool {
    let trimmed = predicate.trim();
    if trimmed == "test" {
        return true;
    }
    if let Some(args) = strip_call_parens(trimmed, "all") {
        return split_top_level_commas(args)
            .into_iter()
            .any(is_test_only_cfg_predicate);
    }
    false
}

#[test]
fn preserves_production_code_after_early_cfg_test_use_and_helper() {
    let source = "\
#[cfg(test)]
use crate::helpers::{foo, bar};

#[cfg(test)]
fn helper() -> Result<(), String> {
    Err(\"inside test helper\".into())
}

fn production() -> Result<(), String> {
    Err(\"real production site\".into())
}

#[cfg(test)]
mod tests {
    fn t() -> Result<(), String> {
        let s = \"}\";
        /* } /* nested } */ */
        Err(\"inside test mod\".into())
    }
}
";
    let stripped = strip_cfg_test_items(source);
    assert!(!stripped.contains("inside test helper"));
    assert!(!stripped.contains("inside test mod"));
    assert!(!stripped.contains("use crate::helpers"));
    assert!(stripped.contains("real production site"));
    assert_eq!(stripped.lines().count(), source.lines().count());
    let prod_line = stripped
        .lines()
        .position(|line| line.contains("real production site"))
        .expect("production line retained");
    let orig_line = source
        .lines()
        .position(|line| line.contains("real production site"))
        .expect("original production line");
    assert_eq!(prod_line, orig_line);
}
