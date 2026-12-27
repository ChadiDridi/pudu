//! Reads ES|QL: `FROM logs | WHERE status >= 500 | STATS n = COUNT(*) BY host`.

use super::ast::{Cmd, Kind, Named, Node, Order, Query, Span};
use super::lex::{real, whole, Lexer, Param, Tok};
use super::val::{Ty, Val};
use crate::error::EsError;

type Res<T> = Result<T, EsError>;

pub fn parse(text: &str, params: Vec<Param>) -> Res<Query> {
    super::lex::sized(text)?;
    let mut p = Parser(Lexer::new(text, false, params));
    let cmds = p.query()?;
    Ok(Query { text: text.into(), cmds, sql: false })
}

struct Parser<'a>(Lexer<'a>);

/// What ends the name of an index that is not in quotes.
const ENDS: &[char] = &['=', '"', '|', ',', '[', ']', ' ', '\t', '\r', '\n', '(', ')'];

impl Parser<'_> {
    fn query(&mut self) -> Res<Vec<Cmd>> {
        let mut out = vec![self.source()?];
        while self.0.op("|")? {
            out.push(self.command()?);
        }
        if *self.0.peek()? != Tok::End {
            return self.0.unexpected("'|' or the end of the query");
        }
        Ok(out)
    }

    fn source(&mut self) -> Res<Cmd> {
        let (t, at) = self.0.take()?;
        let Tok::Word(w) = &t else {
            return self.0.fail(at.start, "a query begins with FROM, ROW or SHOW");
        };
        match w.to_ascii_lowercase().as_str() {
            "from" => self.from(at.start),
            "row" => Ok(Cmd::Row(self.fields()?)),
            "show" => {
                self.0.need_word("info")?;
                Ok(Cmd::Info)
            }
            _ => self.0.fail(
                at.start,
                format!("mismatched input '{w}' expecting {{'explain', 'from', 'row', 'show'}}"),
            ),
        }
    }

    /// The names of indices contain what are operators elsewhere.
    fn index_name(&mut self) -> Res<String> {
        let s = self.0.rest()?;
        if s.starts_with('"') {
            return self.0.string_value();
        }
        // Date math may contain nearly everything.
        let n = match s.starts_with('<') {
            true => s.find('>').map_or(s.len(), |n| n + 1),
            false => s.find(ENDS).unwrap_or(s.len()),
        };
        if n == 0 {
            return self.0.fail(self.0.pos, "expected the name of an index");
        }
        self.0.pos += n;
        self.0.last = self.0.pos;
        // `cluster:"index"`
        if s[..n].ends_with(':') && s[n..].starts_with('"') {
            return Ok(format!("{}{}", &s[..n], self.0.string_value()?));
        }
        Ok(s[..n].into())
    }

    fn from(&mut self, start: usize) -> Res<Cmd> {
        let mut l = vec![self.index_name()?];
        while self.0.op(",")? {
            l.push(self.index_name()?);
        }
        let at = self.0.since(start);
        let bracket = self.0.op("[")?;
        let mut metadata = Vec::new();
        if self.0.word("metadata")? {
            loop {
                metadata.push(self.name()?.0);
                if !self.0.op(",")? {
                    break;
                }
            }
        }
        if bracket {
            self.0.need_op("]")?;
        }
        Ok(Cmd::From { indices: l.join(","), metadata, at })
    }

    fn command(&mut self) -> Res<Cmd> {
        let (t, at) = self.0.take()?;
        let Tok::Word(w) = &t else { return self.0.fail(at.start, "expected a command after '|'") };
        Ok(match w.to_ascii_lowercase().as_str() {
            "where" => Cmd::Where(self.expr()?),
            "eval" => Cmd::Eval(self.fields()?),
            "stats" => {
                let aggs = if self.0.is_word("by")? { vec![] } else { self.aggs()? };
                let by = if self.0.word("by")? { self.fields()? } else { vec![] };
                if aggs.is_empty() && by.is_empty() {
                    return self.0.fail(at.start, "At least one aggregation or grouping expression required");
                }
                Cmd::Stats { aggs, by }
            }
            "keep" | "project" => Cmd::Keep(self.patterns()?),
            "drop" => Cmd::Drop(self.patterns()?),
            "rename" => {
                let mut l = Vec::new();
                loop {
                    let (a, s) = self.pattern()?;
                    let old = self.0.word("as")?;
                    if !old {
                        self.0.need_op("=")?;
                    }
                    let (b, e) = self.pattern()?;
                    let at = Span { start: s.start, end: e.end };
                    l.push(if old { (a, b, at) } else { (b, a, at) });
                    if !self.0.op(",")? {
                        break;
                    }
                }
                Cmd::Rename(l)
            }
            "sort" => {
                let mut l = Vec::new();
                loop {
                    let node = self.expr()?;
                    let desc = self.0.word("desc")?;
                    if !desc {
                        self.0.word("asc")?;
                    }
                    let nulls_first = if self.0.word("nulls")? {
                        let first = self.0.word("first")?;
                        if !first {
                            self.0.need_word("last")?;
                        }
                        first
                    } else {
                        desc
                    };
                    l.push(Order { node, desc, nulls_first });
                    if !self.0.op(",")? {
                        break;
                    }
                }
                Cmd::Sort(l)
            }
            "limit" => Cmd::Limit(self.0.number()?),
            "mv_expand" => {
                let (n, at) = self.name()?;
                Cmd::Expand(n, at)
            }
            "dissect" => {
                let input = self.primary()?;
                let pattern = self.0.string_value()?;
                let mut between = String::new();
                if self.0.word("append_separator")? {
                    self.0.need_op("=")?;
                    between = self.0.string_value()?;
                }
                Cmd::Dissect { input, pattern, between, at: self.0.since(at.start) }
            }
            "grok" => {
                let input = self.primary()?;
                let pattern = self.0.string_value()?;
                Cmd::Grok { input, pattern, at: self.0.since(at.start) }
            }
            "lookup" | "left" => {
                self.0.need_word("join")?;
                let index = self.index_name()?;
                self.0.need_word("on")?;
                let mut on = vec![self.name()?];
                while self.0.op(",")? {
                    on.push(self.name()?);
                }
                Cmd::Lookup { index, on, at: self.0.since(at.start) }
            }
            "enrich" => {
                let policy = self.policy()?;
                let on = if self.0.word("on")? { Some(self.plain()?) } else { None };
                let mut with = Vec::new();
                if self.0.word("with")? {
                    loop {
                        let (a, _) = self.plain()?;
                        let b = if self.0.op("=")? { self.plain()?.0 } else { a.clone() };
                        with.push((a, b));
                        if !self.0.op(",")? {
                            break;
                        }
                    }
                }
                Cmd::Enrich { policy, on, with, at: self.0.since(at.start) }
            }
            _ => {
                return self.0.fail(
                    at.start,
                    format!(
                        "mismatched input '{w}' expecting {{'dissect', 'drop', 'enrich', 'eval', 'grok', 'keep', 'limit', 'lookup', 'mv_expand', 'rename', 'sort', 'stats', 'where'}}"
                    ),
                )
            }
        })
    }

    /// The name of an enrich policy. Before it may be told where it runs, which is always here.
    fn policy(&mut self) -> Res<(String, Span)> {
        let s = self.0.rest()?;
        let at = self.0.pos;
        if s.is_empty() || s.starts_with('|') {
            return self.0.fail(at, "missing ENRICH_POLICY_NAME");
        }
        if s.starts_with('"') {
            return self.0.fail(at, "token recognition error at: '\"'");
        }
        let n = self.index_name()?;
        let name = match n.split_once(':') {
            None => n,
            Some((w, p)) if ["_any", "_coordinator", "_remote"].contains(&w.to_lowercase().as_str()) => {
                p.into()
            }
            Some((w, _)) => {
                let m = "ENRICH policy qualifier needs to be one of [_ANY, _COORDINATOR, _REMOTE]";
                return self.0.fail(at, format!("Unrecognized value [{w}], {m}"));
            }
        };
        Ok((name, self.0.since(at)))
    }

    /// The name of one column of an enrich policy.
    fn plain(&mut self) -> Res<(String, Span)> {
        let start = self.0.at()?;
        if matches!(self.0.peek()?, Tok::Quoted(_)) {
            return self.name();
        }
        let (p, at) = self.pattern()?;
        if p.contains('*') {
            let m = "Using wildcards [*] in ENRICH WITH projections is not allowed";
            return self.0.fail(start, format!("{m}, found [{p}]"));
        }
        Ok((p, at))
    }

    /// A name such as `a.b` or `` `odd name` ``.
    fn name(&mut self) -> Res<(String, Span)> {
        let start = self.0.at()?;
        let mut out = String::new();
        loop {
            match self.0.take()? {
                (Tok::Word(w) | Tok::Quoted(w), _) => out.push_str(&w),
                (Tok::Param(p, _), at) => match self.0.param(&p, at.start)?.value {
                    Val::Str(s) => out.push_str(&s),
                    _ => return self.0.fail(at.start, "expected the name of a column"),
                },
                (t, at) => {
                    let what = &self.0.text[at.start..at.end];
                    let what = if t == Tok::End { "<EOF>" } else { what };
                    return self.0.fail(at.start, format!("mismatched input '{what}' expecting a name"));
                }
            }
            if !self.0.op(".")? {
                return Ok((out, self.0.since(start)));
            }
            out.push('.');
        }
    }

    /// The same, in which `*` stands for anything.
    fn pattern(&mut self) -> Res<(String, Span)> {
        let start = self.0.at()?;
        let mut out = String::new();
        loop {
            // There is no space within a pattern.
            if !out.is_empty() && self.0.at()? != self.0.last {
                break;
            }
            match self.0.peek()?.clone() {
                Tok::Word(w) => out.push_str(&w),
                // Here a star is a star.
                Tok::Quoted(w) => out.push_str(&w.replace('*', "\\*")),
                Tok::Int(w) | Tok::Dec(w) if !out.is_empty() => out.push_str(&w),
                Tok::Op(o @ ("*" | "." | "-")) if o != "-" || !out.is_empty() => out.push_str(o),
                Tok::Param(p, _) => {
                    let at = self.0.at()?;
                    match self.0.param(&p, at)?.value {
                        Val::Str(s) => out.push_str(&s),
                        _ => return self.0.fail(at, "expected the name of a column"),
                    }
                }
                _ => break,
            }
            self.0.take()?;
        }
        if out.is_empty() {
            return self.0.unexpected("the name of a column");
        }
        Ok((out, self.0.since(start)))
    }

    fn patterns(&mut self) -> Res<Vec<(String, Span)>> {
        let mut l = vec![self.pattern()?];
        while self.0.op(",")? {
            l.push(self.pattern()?);
        }
        Ok(l)
    }

    fn fields(&mut self) -> Res<Vec<Named>> {
        let mut l = vec![self.field()?];
        while self.0.op(",")? {
            l.push(self.field()?);
        }
        Ok(l)
    }

    /// `x = 1 + 2`, or only `1 + 2`.
    fn field(&mut self) -> Res<Named> {
        let start = self.0.at()?;
        let e = self.expr()?;
        if let (Kind::Name(n), true) = (&e.kind, self.0.is_op("=")?) {
            self.0.take()?;
            return Ok(Named { name: n.clone(), node: self.expr()? });
        }
        let name = match &e.kind {
            Kind::Name(n) => n.clone(),
            _ => self.0.text[start..self.0.last].to_string(),
        };
        Ok(Named { name, node: e })
    }

    /// Like fields, but each can be about some of the rows.
    fn aggs(&mut self) -> Res<Vec<Named>> {
        let mut l = Vec::new();
        loop {
            let start = self.0.at()?;
            let named = self.field()?;
            l.push(if self.0.word("where")? {
                let cond = self.expr()?;
                let at = self.0.since(named.node.at.start);
                // What has no name is called like everything that was written.
                let own = matches!(&named.node.kind, Kind::Name(n) if *n == named.name)
                    || self.0.text[start..].starts_with(&named.name) && named.node.at.start == start;
                let name = if own { self.0.text[start..self.0.last].into() } else { named.name };
                Named { name, node: Node { at, kind: Kind::Only(named.node.into(), cond.into()) } }
            } else {
                named
            });
            if !self.0.op(",")? {
                return Ok(l);
            }
        }
    }

    fn expr(&mut self) -> Res<Node> {
        let depth = self.0.depth;
        if depth >= super::lex::DEPTH {
            return self.0.fail(self.0.pos, "the query is nested too deeply");
        }
        self.0.depth += 1;
        let r = self.or();
        self.0.depth = depth;
        r
    }

    fn or(&mut self) -> Res<Node> {
        let mut l = vec![self.and()?];
        while self.0.word("or")? {
            l.push(self.and()?);
        }
        Ok(joined("or", l))
    }

    fn and(&mut self) -> Res<Node> {
        let mut l = vec![self.not()?];
        while self.0.word("and")? {
            l.push(self.not()?);
        }
        Ok(joined("and", l))
    }

    fn not(&mut self) -> Res<Node> {
        let start = self.0.at()?;
        let mut n = 0;
        while self.0.word("not")? {
            n += 1;
        }
        let e = self.comparison()?;
        Ok(match n {
            0 => e,
            n if n % 2 == 0 => e,
            _ => Node::call(self.0.since(start), "not", vec![e]),
        })
    }

    fn comparison(&mut self) -> Res<Node> {
        let start = self.0.at()?;
        let a = self.sum()?;
        let at = |p: &Self| p.0.since(start);
        if let Some(o) = self.0.one_of(&["==", "!=", "<=", ">=", "<", ">", "=~"])? {
            let b = self.sum()?;
            return Ok(Node::call(at(self), if o == "=~" { "equals_ignore_case" } else { o }, vec![a, b]));
        }
        if self.0.op(":")? {
            let b = self.primary()?;
            return Ok(Node::call(at(self), "match", vec![a, b]));
        }
        if self.0.word("is")? {
            let not = self.0.word("not")?;
            self.0.need_word("null")?;
            return Ok(Node::call(at(self), if not { "is_not_null" } else { "is_null" }, vec![a]));
        }
        let not = self.0.is_word("not")? && {
            self.0.take()?;
            true
        };
        let e = if self.0.word("in")? {
            self.0.need_op("(")?;
            let mut l = vec![a, self.expr()?];
            while self.0.op(",")? {
                l.push(self.expr()?);
            }
            self.0.need_op(")")?;
            Node::call(at(self), "in", l)
        } else if self.0.is_word("like")? || self.0.is_word("rlike")? {
            let how = if self.0.word("like")? { "like" } else { "rlike" };
            if how == "rlike" {
                self.0.take()?;
            }
            let mut l = vec![a];
            if self.0.op("(")? {
                loop {
                    l.push(self.sum()?);
                    if !self.0.op(",")? {
                        break;
                    }
                }
                self.0.need_op(")")?;
            } else {
                l.push(self.sum()?);
            }
            Node::call(at(self), how, l)
        } else if not {
            return self.0.unexpected("IN, LIKE or RLIKE");
        } else {
            return Ok(a);
        };
        Ok(if not { Node::call(at(self), "not", vec![e]) } else { e })
    }

    fn sum(&mut self) -> Res<Node> {
        let start = self.0.at()?;
        let mut a = self.product()?;
        while let Some(o) = self.0.one_of(&["+", "-"])? {
            self.0.link()?;
            let b = self.product()?;
            a = Node::call(self.0.since(start), o, vec![a, b]);
        }
        Ok(a)
    }

    fn product(&mut self) -> Res<Node> {
        let start = self.0.at()?;
        let mut a = self.unary()?;
        while let Some(o) = self.0.one_of(&["*", "/", "%"])? {
            self.0.link()?;
            let b = self.unary()?;
            a = Node::call(self.0.since(start), o, vec![a, b]);
        }
        Ok(a)
    }

    fn unary(&mut self) -> Res<Node> {
        let start = self.0.at()?;
        let mut minus = false;
        while let Some(o) = self.0.one_of(&["-", "+"])? {
            minus ^= o == "-";
        }
        if !minus {
            return self.cast();
        }
        // The smallest number has no positive counterpart.
        if let Tok::Int(_) | Tok::Dec(_) = self.0.peek()? {
            return self.constant(true, start);
        }
        let e = self.cast()?;
        Ok(Node::call(self.0.since(start), "neg", vec![e]))
    }

    fn cast(&mut self) -> Res<Node> {
        let start = self.0.at()?;
        let mut e = self.primary()?;
        while self.0.op("::")? {
            self.0.link()?;
            let (t, at) = self.name()?;
            let Some(ty) = Ty::parse(&t.to_ascii_lowercase()) else {
                return self.0.fail(at.start, format!("Unknown data type named [{t}]"));
            };
            e = Node { at: self.0.since(start), kind: Kind::Cast(e.into(), ty) };
        }
        Ok(e)
    }

    /// A number, and a time if a unit follows.
    fn constant(&mut self, minus: bool, start: usize) -> Res<Node> {
        let (t, _) = self.0.take()?;
        let at = self.0.since(start);
        let n = match &t {
            Tok::Int(s) => whole(s, at, minus),
            Tok::Dec(s) => real(s, at, minus),
            _ => return self.0.fail(start, "expected a number"),
        };
        let unit = match self.0.peek()? {
            Tok::Word(w) => unit(w),
            _ => None,
        };
        let (Some((months, ms, ty)), Kind::Lit(Val::Int(n), _)) = (unit, &n.kind) else {
            // Casts of numbers bind to them.
            return Ok(n);
        };
        self.0.take()?;
        let at = self.0.since(start);
        match (i32::try_from(*n).ok().and_then(|n| n.checked_mul(months)), n.checked_mul(ms)) {
            (Some(m), Some(ms)) => Ok(Node::lit(at, Val::Span(m, ms), ty)),
            _ => self.0.fail(start, "this is too long"),
        }
    }

    fn primary(&mut self) -> Res<Node> {
        let start = self.0.at()?;
        match self.0.peek()?.clone() {
            Tok::Int(_) | Tok::Dec(_) => self.constant(false, start),
            Tok::Str(s) => {
                let (_, at) = self.0.take()?;
                Ok(Node::lit(at, Val::str(s), Ty::Keyword))
            }
            Tok::Param(p, name) => {
                let (_, at) = self.0.take()?;
                let p = self.0.param(&p, at.start)?;
                if let (true, Val::Str(s)) = (name, &p.value) {
                    if self.0.op("(")? {
                        return self.arguments(s.to_ascii_lowercase(), start);
                    }
                    return Ok(Node::name(at, s.to_string()));
                }
                Ok(Node::lit(at, p.value, p.ty))
            }
            Tok::Op("(") => {
                self.0.take()?;
                let e = self.expr()?;
                self.0.need_op(")")?;
                Ok(Node { at: self.0.since(start), ..e })
            }
            Tok::Op("[") => {
                self.0.take()?;
                let (mut l, mut ty) = (Vec::new(), Ty::Null);
                loop {
                    let at = self.0.at()?;
                    if *self.0.peek()? == Tok::Op("[") {
                        return self.0.fail(at, "a list cannot be in another one");
                    }
                    let one = self.unary()?;
                    let Kind::Lit(v, t) = one.kind else {
                        return self.0.fail(one.at.start, "only constants can be in a list");
                    };
                    let Some(both) = ty.with(t) else {
                        return self.0.fail(one.at.start, "the values of a list have different types");
                    };
                    ty = both;
                    l.push(v);
                    if !self.0.op(",")? {
                        break;
                    }
                }
                self.0.need_op("]")?;
                if ty == Ty::Double {
                    l.iter_mut().for_each(|v| *v = v.as_num().map_or(Val::Null, Val::Num));
                }
                Ok(Node::lit(self.0.since(start), Val::many(l), ty))
            }
            Tok::Word(w) => {
                let lower = w.to_ascii_lowercase();
                match lower.as_str() {
                    "null" => {
                        let (_, at) = self.0.take()?;
                        return Ok(Node::lit(at, Val::Null, Ty::Null));
                    }
                    "true" | "false" => {
                        let (_, at) = self.0.take()?;
                        return Ok(Node::lit(at, Val::Bool(lower == "true"), Ty::Bool));
                    }
                    _ => {}
                }
                let (n, at) = self.name()?;
                if n == w && self.0.op("(")? {
                    return self.arguments(lower, start);
                }
                Ok(Node::name(at, n))
            }
            Tok::Quoted(_) => {
                let (n, at) = self.name()?;
                Ok(Node::name(at, n))
            }
            _ => self.0.unexpected("an expression"),
        }
    }

    fn arguments(&mut self, name: String, start: usize) -> Res<Node> {
        let mut l = Vec::new();
        if !self.0.op(")")? {
            loop {
                let at = self.0.at()?;
                if self.0.op("*")? {
                    l.push(Node { at: self.0.since(at), kind: Kind::Star });
                } else if self.0.op("{")? {
                    // Options come as names and values in turn.
                    while !self.0.op("}")? {
                        let at = self.0.at()?;
                        let k = self.0.string_value()?;
                        l.push(Node::name(self.0.since(at), format!("{{{k}")));
                        self.0.need_op(":")?;
                        l.push(self.unary()?);
                        self.0.op(",")?;
                    }
                } else {
                    l.push(self.expr()?);
                }
                if !self.0.op(",")? {
                    break;
                }
            }
            self.0.need_op(")")?;
        }
        Ok(Node::call(self.0.since(start), &name, l))
    }
}

/// `a AND b AND c` as one, so that long ones are not deep.
pub fn joined(how: &str, mut l: Vec<Node>) -> Node {
    if l.len() == 1 {
        return l.remove(0);
    }
    let at = Span { start: l[0].at.start, end: l[l.len() - 1].at.end };
    joined_at(at, how, l)
}

/// The same with parts that may be such chains themselves.
pub fn joined_at(at: Span, how: &str, l: Vec<Node>) -> Node {
    let mut all = Vec::with_capacity(l.len());
    for n in l {
        match n.kind {
            Kind::Call(f, l) if f == how => all.extend(l),
            _ => all.push(n),
        }
    }
    Node::call(at, how, all)
}

/// Months and milliseconds of a unit.
pub fn unit(w: &str) -> Option<(i32, i64, Ty)> {
    const DAY: i64 = 86_400_000;
    Some(match w.to_ascii_lowercase().as_str() {
        "millisecond" | "milliseconds" | "ms" => (0, 1, Ty::Duration),
        "second" | "seconds" | "sec" | "s" => (0, 1000, Ty::Duration),
        "minute" | "minutes" | "min" => (0, 60_000, Ty::Duration),
        "hour" | "hours" | "h" => (0, 3_600_000, Ty::Duration),
        "day" | "days" | "d" => (0, DAY, Ty::Period),
        "week" | "weeks" | "w" => (0, 7 * DAY, Ty::Period),
        "month" | "months" | "mo" => (1, 0, Ty::Period),
        "quarter" | "quarters" | "q" => (3, 0, Ty::Period),
        "year" | "years" | "yr" | "y" => (12, 0, Ty::Period),
        _ => return None,
    })
}

/// `3 days` in a text.
pub fn span(s: &str) -> Option<(Val, Ty)> {
    let (n, u) = s.trim().split_once(char::is_whitespace)?;
    let n: i32 = n.parse().ok()?;
    let (m, ms, ty) = unit(u.trim())?;
    Some((Val::Span(n.checked_mul(m)?, i64::from(n).checked_mul(ms)?), ty))
}
