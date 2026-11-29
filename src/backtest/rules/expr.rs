//! The condition language of strategy files (`rsi($period) < $oversold and
//! close > sma(200)`): the tokenizer, the parser and the AST that `rules.rs`
//! binds to parameters and indicators. This file uses nothing else from the
//! crate (only `anyhow`), so `fuzz/` can compile it on its own with `#[path]`;
//! keep `crate::` paths out of it.

use anyhow::{Result, anyhow, bail};
use std::fmt;

// ── AST ──

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    CrossAbove,
    CrossBelow,
}

/// A value expression as written, before parameters are bound.
#[derive(Debug, Clone)]
pub(super) enum Expr {
    Num(f64),
    Param(String),
    Call(String, Vec<Expr>),
    Neg(Box<Expr>),
    Bin(ArithOp, Box<Expr>, Box<Expr>),
}

#[derive(Debug, Clone)]
pub(super) enum BoolExpr {
    Cmp(CmpOp, Expr, Expr),
    And(Box<BoolExpr>, Box<BoolExpr>),
    Or(Box<BoolExpr>, Box<BoolExpr>),
    Not(Box<BoolExpr>),
}

impl Expr {
    pub(super) fn params(&self, out: &mut Vec<String>) {
        match self {
            Expr::Num(_) => {}
            Expr::Param(p) => out.push(p.clone()),
            Expr::Call(_, args) => args.iter().for_each(|a| a.params(out)),
            Expr::Neg(e) => e.params(out),
            Expr::Bin(_, a, b) => {
                a.params(out);
                b.params(out);
            }
        }
    }
}

impl BoolExpr {
    pub(super) fn params(&self, out: &mut Vec<String>) {
        match self {
            BoolExpr::Cmp(_, a, b) => {
                a.params(out);
                b.params(out);
            }
            BoolExpr::And(a, b) | BoolExpr::Or(a, b) => {
                a.params(out);
                b.params(out);
            }
            BoolExpr::Not(e) => e.params(out),
        }
    }
}

// ── Parser ──

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Ident(String),
    Param(String),
    LParen,
    RParen,
    Comma,
    Plus,
    Minus,
    Star,
    Slash,
    Cmp(CmpOp),
    And,
    Or,
    Not,
}

impl fmt::Display for Tok {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Tok::Num(v) => write!(f, "`{v}`"),
            Tok::Ident(s) => write!(f, "`{s}`"),
            Tok::Param(s) => write!(f, "`${s}`"),
            Tok::LParen => write!(f, "`(`"),
            Tok::RParen => write!(f, "`)`"),
            Tok::Comma => write!(f, "`,`"),
            Tok::Plus => write!(f, "`+`"),
            Tok::Minus => write!(f, "`-`"),
            Tok::Star => write!(f, "`*`"),
            Tok::Slash => write!(f, "`/`"),
            Tok::Cmp(op) => write!(
                f,
                "`{}`",
                match op {
                    CmpOp::Lt => "<",
                    CmpOp::Le => "<=",
                    CmpOp::Gt => ">",
                    CmpOp::Ge => ">=",
                    CmpOp::CrossAbove => "crosses_above",
                    CmpOp::CrossBelow => "crosses_below",
                }
            ),
            Tok::And => write!(f, "`and`"),
            Tok::Or => write!(f, "`or`"),
            Tok::Not => write!(f, "`not`"),
        }
    }
}

fn tokenize(s: &str) -> Result<Vec<Tok>> {
    let chars: Vec<char> = s.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    let word = |i: &mut usize| {
        let start = *i;
        while *i < chars.len() && (chars[*i].is_ascii_alphanumeric() || chars[*i] == '_') {
            *i += 1;
        }
        chars[start..*i].iter().collect::<String>()
    };
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match c {
            c if c.is_whitespace() => i += 1,
            c if c.is_ascii_digit() || (c == '.' && next.is_some_and(|n| n.is_ascii_digit())) => {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                    i += 1;
                }
                let text: String = chars[start..i].iter().collect();
                let v = text
                    .parse()
                    .map_err(|_| anyhow!("`{text}` is not a number"))?;
                toks.push(Tok::Num(v));
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let w = word(&mut i).to_ascii_lowercase();
                let after_crosses = toks.last() == Some(&Tok::Ident("crosses".into()));
                let tok = match w.as_str() {
                    "and" => Tok::And,
                    "or" => Tok::Or,
                    "not" => Tok::Not,
                    "crosses_above" => Tok::Cmp(CmpOp::CrossAbove),
                    "crosses_below" => Tok::Cmp(CmpOp::CrossBelow),
                    "above" if after_crosses => Tok::Cmp(CmpOp::CrossAbove),
                    "below" if after_crosses => Tok::Cmp(CmpOp::CrossBelow),
                    _ => Tok::Ident(w),
                };
                if matches!(tok, Tok::Cmp(_)) && after_crosses {
                    toks.pop();
                }
                toks.push(tok);
            }
            '$' => {
                i += 1;
                let w = word(&mut i);
                if w.is_empty() {
                    bail!("`$` must be followed by a parameter name, e.g. $period");
                }
                toks.push(Tok::Param(w));
            }
            '(' | ')' | ',' | '+' | '-' | '*' | '/' => {
                toks.push(match c {
                    '(' => Tok::LParen,
                    ')' => Tok::RParen,
                    ',' => Tok::Comma,
                    '+' => Tok::Plus,
                    '-' => Tok::Minus,
                    '*' => Tok::Star,
                    _ => Tok::Slash,
                });
                i += 1;
            }
            '<' | '>' => {
                let eq = next == Some('=');
                toks.push(Tok::Cmp(match (c, eq) {
                    ('<', true) => CmpOp::Le,
                    ('<', false) => CmpOp::Lt,
                    ('>', true) => CmpOp::Ge,
                    _ => CmpOp::Gt,
                }));
                i += if eq { 2 } else { 1 };
            }
            '&' if next == Some('&') => {
                toks.push(Tok::And);
                i += 2;
            }
            '|' if next == Some('|') => {
                toks.push(Tok::Or);
                i += 2;
            }
            '=' | '!' => bail!(
                "`{c}` is not supported — compare with <, <=, >, >=, crosses_above or \
                 crosses_below, and negate with `not`"
            ),
            c => bail!("unexpected character `{c}`"),
        }
    }
    if toks.contains(&Tok::Ident("crosses".into())) {
        bail!("write `crosses_above` or `crosses_below` (or `crosses above`)");
    }
    Ok(toks)
}

/// The most tokens (numbers, names, operators, parentheses) one condition may
/// have. Real conditions have a few dozen. The parser recurses once per
/// nesting level and the AST is as deep as its longest chain of operators, so
/// without a bound a long condition in a strategy file overflows the stack.
const MAX_TOKENS: usize = 256;

/// One condition, `rsi($period) < 30 and close > sma(200)`, as an AST.
pub(super) fn parse_condition(s: &str) -> Result<BoolExpr> {
    let toks = tokenize(s)?;
    if toks.is_empty() {
        bail!("empty condition");
    }
    if toks.len() > MAX_TOKENS {
        bail!(
            "condition is too long: {} numbers, names and operators, at most {MAX_TOKENS}",
            toks.len()
        );
    }
    let mut p = Parser { toks, pos: 0 };
    let e = p.or()?;
    if let Some(t) = p.peek() {
        bail!("unexpected {t} after a complete condition");
    }
    Ok(e)
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn eat(&mut self, t: &Tok) -> bool {
        if self.peek() == Some(t) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn found(&self) -> String {
        self.peek()
            .map_or("the end of the condition".into(), |t| t.to_string())
    }

    fn or(&mut self) -> Result<BoolExpr> {
        let mut l = self.and()?;
        while self.eat(&Tok::Or) {
            l = BoolExpr::Or(Box::new(l), Box::new(self.and()?));
        }
        Ok(l)
    }

    fn and(&mut self) -> Result<BoolExpr> {
        let mut l = self.not()?;
        while self.eat(&Tok::And) {
            l = BoolExpr::And(Box::new(l), Box::new(self.not()?));
        }
        Ok(l)
    }

    fn not(&mut self) -> Result<BoolExpr> {
        if self.eat(&Tok::Not) {
            return Ok(BoolExpr::Not(Box::new(self.not()?)));
        }
        // `(` opens either a grouped condition or a grouped value; try the
        // condition first and fall back to a comparison.
        if self.peek() == Some(&Tok::LParen) {
            let save = self.pos;
            self.pos += 1;
            if let Ok(e) = self.or()
                && self.eat(&Tok::RParen)
                && !matches!(
                    self.peek(),
                    Some(Tok::Cmp(_) | Tok::Plus | Tok::Minus | Tok::Star | Tok::Slash)
                )
            {
                return Ok(e);
            }
            self.pos = save;
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Result<BoolExpr> {
        let l = self.sum()?;
        let op = match self.peek() {
            Some(Tok::Cmp(op)) => *op,
            _ => bail!(
                "expected <, <=, >, >=, crosses_above or crosses_below, found {}",
                self.found()
            ),
        };
        self.pos += 1;
        let r = self.sum()?;
        Ok(BoolExpr::Cmp(op, l, r))
    }

    fn sum(&mut self) -> Result<Expr> {
        let mut l = self.product()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Plus) => ArithOp::Add,
                Some(Tok::Minus) => ArithOp::Sub,
                _ => return Ok(l),
            };
            self.pos += 1;
            l = Expr::Bin(op, Box::new(l), Box::new(self.product()?));
        }
    }

    fn product(&mut self) -> Result<Expr> {
        let mut l = self.unary()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Star) => ArithOp::Mul,
                Some(Tok::Slash) => ArithOp::Div,
                _ => return Ok(l),
            };
            self.pos += 1;
            l = Expr::Bin(op, Box::new(l), Box::new(self.unary()?));
        }
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.eat(&Tok::Minus) {
            return Ok(Expr::Neg(Box::new(self.unary()?)));
        }
        if self.eat(&Tok::Plus) {
            return self.unary();
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr> {
        let tok = self.peek().cloned();
        match tok {
            Some(Tok::Num(v)) => {
                self.pos += 1;
                Ok(Expr::Num(v))
            }
            Some(Tok::Param(p)) => {
                self.pos += 1;
                Ok(Expr::Param(p))
            }
            Some(Tok::Ident(name)) => {
                self.pos += 1;
                let mut args = Vec::new();
                if self.eat(&Tok::LParen) && !self.eat(&Tok::RParen) {
                    loop {
                        args.push(self.sum()?);
                        if self.eat(&Tok::RParen) {
                            break;
                        }
                        if !self.eat(&Tok::Comma) {
                            bail!("expected `,` or `)` in {name}(...), found {}", self.found());
                        }
                    }
                }
                Ok(Expr::Call(name, args))
            }
            Some(Tok::LParen) => {
                self.pos += 1;
                let e = self.sum()?;
                if !self.eat(&Tok::RParen) {
                    bail!("expected `)`, found {}", self.found());
                }
                Ok(e)
            }
            _ => bail!(
                "expected a number, $parameter or indicator, found {}",
                self.found()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_huge_condition_is_an_error_not_a_stack_overflow() {
        // Each of these used to overflow the stack (`backtest strategies
        // FILE.toml` aborted): the parser recursed once per `-`, `not` or `(`,
        // and a long chain of `+` or `and` built an AST that deep.
        let deep = [
            format!("{}1 < close", "-".repeat(50_000)),
            format!("{}close > 1", "not ".repeat(50_000)),
            format!("{}close > 1{}", "(".repeat(50_000), ")".repeat(50_000)),
            format!("close{} > 1", " + close".repeat(50_000)),
            format!("close > 1{}", " and close > 1".repeat(30_000)),
        ];
        for cond in &deep {
            let err = parse_condition(cond).unwrap_err().to_string();
            assert!(err.contains("too long"), "{err}");
        }
    }

    #[test]
    fn conditions_up_to_the_token_limit_parse() {
        // 126 nested parentheses around three tokens: 255 tokens.
        let nested = format!("{}close > 1{}", "(".repeat(126), ")".repeat(126));
        // A sign, 126 additions and a comparison: 256 tokens.
        let chain = format!("-close{} > $x", " + close".repeat(126));
        for cond in [&nested, &chain] {
            let ast = parse_condition(cond).unwrap();
            let mut params = Vec::new();
            ast.params(&mut params);
            assert_eq!(params.len(), usize::from(cond == &chain));
        }
        let over = format!("-close{} > $x", " + close".repeat(127));
        let err = parse_condition(&over).unwrap_err().to_string();
        assert!(err.contains("258 numbers"), "{err}");
    }
}
