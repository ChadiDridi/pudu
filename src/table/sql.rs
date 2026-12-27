//! Reads SQL: `SELECT host, COUNT(*) FROM logs WHERE status >= 500 GROUP BY host`. It becomes the same
//! commands that ES|QL has.

use std::cell::Cell;
use std::collections::HashMap;

use super::aggs;
use super::ast::{Cmd, Kind, Named, Node, Order, Query, Span};
use super::lex::{real, whole, Lexer, Param, Tok, DEPTH};
use super::val::{Ty, Val};
use crate::error::EsError;

type Res<T> = Result<T, EsError>;

const DAY: i64 = 86_400_000;

/// What a statement is.
#[derive(Debug)]
pub enum Said {
    Query(Query),
    /// The names of indices, by a pattern with `*` and `?`.
    Tables(Option<String>),
    /// The fields of an index.
    Columns(String),
    Functions(Option<String>),
    Catalogs,
}

/// Who asks, and where.
pub struct About<'a> {
    pub cluster: &'a str,
    pub user: Option<&'a str>,
}

pub fn parse(text: &str, params: Vec<Param>, about: &About<'_>) -> Res<Said> {
    super::lex::sized(text)?;
    let mut p = Parser { l: Lexer::new(text, true, params), about, alias: vec![], copies: Cell::new(0) };
    let mut said = p.statement()?;
    p.l.op(";")?;
    if *p.l.peek()? != Tok::End {
        return p.l.unexpected("the end of the statement");
    }
    if let Said::Query(q) = &mut said {
        q.text = text.into();
    }
    Ok(said)
}

/// Words that end an expression, and so cannot be another name for it without `AS`.
const RESERVED: [&str; 38] = [
    "and", "as", "asc", "between", "by", "desc", "else", "end", "escape", "for", "from", "full", "group",
    "having", "in", "inner", "is", "join", "left", "like", "limit", "natural", "not", "nulls", "offset",
    "on", "or", "order", "pivot", "right", "rlike", "select", "then", "union", "using", "when", "where",
    "with",
];

struct Parser<'a> {
    l: Lexer<'a>,
    about: &'a About<'a>,
    /// Other names of the tables of the queries that this is in.
    alias: Vec<Option<String>>,
    /// How many parts of the query were copied to somewhere else.
    copies: Cell<usize>,
}

/// Copies of copies would soon be more than there is memory for.
const COPIES: usize = 100_000;
/// No query needs more columns than this.
const COLUMNS: usize = 10_000;

struct Item {
    node: Node,
    alias: Option<String>,
    label: String,
}

/// The names of what a query computes before it is shown. Nobody else can have such names.
fn hidden(kind: char, n: usize) -> String {
    format!("\u{1}{kind}{n}")
}

fn has_agg(n: &Node) -> bool {
    let mut found = false;
    n.walk(&mut |n| found |= matches!(&n.kind, Kind::Call(f, _) if aggs::find(f).is_some()));
    found
}

/// A condition as an index answers it, which is how Elasticsearch understands SQL: rows without a value
/// are among those that are not something. `not` is whether the opposite is wanted.
fn found(n: Node, not: bool) -> Node {
    let at = n.at;
    let is_name = |n: &Node| matches!(n.kind, Kind::Name(_));
    let fixed = |n: &Node| {
        let mut names = false;
        n.walk(&mut |n| names |= matches!(n.kind, Kind::Name(_)));
        !names
    };
    let Kind::Call(f, l) = n.kind else {
        return if not { Node::call(at, "not", vec![n]) } else { n };
    };
    // One column and constants.
    let simple = l.iter().filter(|n| is_name(n)).count() == 1 && l.iter().all(|n| is_name(n) || fixed(n));
    let same = |f: &str, l| Node::call(at, f, l);
    // `= '2024-12-20'` finds all of that day. Whether it is about a date is known later.
    let day = |n: &Node| {
        let Kind::Lit(Val::Str(s), _) = &n.kind else { return false };
        let digits = s.bytes().take_while(u8::is_ascii_digit).count();
        digits == 4 && matches!(s.as_bytes().get(4), None | Some(b'-'))
    };
    let opposite = |f: &str| {
        let l = [("==", "!="), ("<", ">="), (">", "<="), ("is_null", "is_not_null")];
        l.iter().find_map(|(a, b)| (*a == f).then_some(*b).or((*b == f).then_some(*a)))
    };
    let (f, mut l) = (f, l);
    if simple
        && matches!(f.as_str(), "==" | "!=" | "in")
        && l.iter().any(day)
        && (f != "in" || is_name(&l[0]))
    {
        if !is_name(&l[0]) {
            l.swap(0, 1);
        }
        let e = same("is during", l);
        return if (f == "!=") != not { same("not true", vec![e]) } else { e };
    }
    match f.as_str() {
        "not" => match l.into_iter().next() {
            Some(n) => found(n, !not),
            None => same("not", vec![]),
        },
        "and" | "or" => {
            let f = if (f == "and") != not { "and" } else { "or" };
            super::esql::joined_at(at, f, l.into_iter().map(|n| found(n, not)).collect())
        }
        "!=" if not => same("==", l),
        "==" if not && !simple => same("!=", l),
        "!=" | "==" if (f == "!=") != not && simple => same("not true", vec![same("==", l)]),
        f if not && opposite(f).is_some() => same(opposite(f).unwrap_or(f), l),
        f if not && simple => same("not true", vec![same(f, l)]),
        f if not => same("not", vec![same(f, l)]),
        f => same(f, l),
    }
}

/// Puts what other names stand for in their places, but not in aggregations: they are about columns.
fn named(n: &Node, all: &HashMap<String, Node>) -> Node {
    let kind = match &n.kind {
        Kind::Name(a) => return all.get(a).unwrap_or(n).clone(),
        Kind::Call(f, l) if aggs::find(f).is_none() => {
            Kind::Call(f.clone(), l.iter().map(|n| named(n, all)).collect())
        }
        Kind::Cast(e, t) => Kind::Cast(named(e, all).into(), *t),
        Kind::Typed(e, t) => Kind::Typed(named(e, all).into(), t),
        k => k.clone(),
    };
    Node { at: n.at, kind }
}

impl Parser<'_> {
    /// A part of the query for one more place.
    fn copy(&self, n: &Node) -> Res<Node> {
        self.copied(n)?;
        Ok(n.clone())
    }

    fn copied(&self, n: &Node) -> Res<()> {
        let mut count = self.copies.get();
        n.walk(&mut |_| count += 1);
        self.copies.set(count);
        if count > COPIES {
            return self
                .l
                .fail(n.at.start, "the query is too large with everything that its names stand for");
        }
        Ok(())
    }

    /// See `named`.
    fn named(&self, n: &Node, all: &HashMap<String, Node>) -> Res<Node> {
        let mut size = Ok(());
        n.walk(&mut |n| {
            if let (Kind::Name(a), Ok(())) = (&n.kind, &size) {
                size = all.get(a).map_or(Ok(()), |n| self.copied(n));
            }
        });
        size.map(|()| named(n, all))
    }

    fn statement(&mut self) -> Res<Said> {
        if self.l.is_word("select")? || self.l.is_op("(")? {
            return Ok(Said::Query(Query { text: String::new(), cmds: self.select()?, sql: true }));
        }
        let at = self.l.at()?;
        if self.l.word("describe")? || self.l.word("desc")? {
            return Ok(Said::Columns(self.table()?));
        }
        if self.l.word("show")? {
            if self.l.word("tables")? {
                self.l.words(&["include", "frozen"])?;
                return Ok(Said::Tables(self.pattern()?));
            }
            if self.l.word("columns")? {
                self.l.words(&["include", "frozen"])?;
                if !self.l.word("from")? {
                    self.l.need_word("in")?;
                }
                return Ok(Said::Columns(self.table()?));
            }
            if self.l.word("functions")? {
                return Ok(Said::Functions(self.pattern()?));
            }
            if self.l.word("catalogs")? {
                return Ok(Said::Catalogs);
            }
            return self.l.unexpected("TABLES, COLUMNS, FUNCTIONS or CATALOGS");
        }
        for w in ["explain", "debug", "sys", "with", "insert", "update", "delete", "create", "drop", "alter"]
        {
            if self.l.is_word(w)? {
                return self.l.fail(
                    at,
                    format!("{} is not supported, only SELECT, SHOW and DESCRIBE", w.to_uppercase()),
                );
            }
        }
        self.l.unexpected("SELECT, SHOW or DESCRIBE")
    }

    /// `LIKE 'a%'`, or only a name. As a pattern with `*` and `?`.
    fn pattern(&mut self) -> Res<Option<String>> {
        if self.l.word("like")? {
            return Ok(Some(self.like()?));
        }
        match self.l.peek()? {
            Tok::End | Tok::Op(_) => Ok(None),
            _ => Ok(Some(self.table()?)),
        }
    }

    /// The name of an index, or a pattern. That of its cluster can stand in front of it.
    fn table(&mut self) -> Res<String> {
        let n = self.table_part()?;
        let quoted = |t: &Tok| matches!(t, Tok::Quoted(_));
        if n.ends_with(':') && quoted(self.l.peek()?) || !n.contains(':') && self.l.op(":")? {
            let colon = if n.ends_with(':') { "" } else { ":" };
            return Ok(format!("{n}{colon}{}", self.table_part()?));
        }
        Ok(n)
    }

    fn table_part(&mut self) -> Res<String> {
        if let Tok::Quoted(_) = self.l.peek()? {
            if let (Tok::Quoted(s), _) = self.l.take()? {
                return Ok(s);
            }
        }
        let (n, at) = self.l.raw(|c| c.is_alphanumeric() || "_.*-@:".contains(c))?;
        if n.is_empty() {
            return self
                .l
                .fail(at, "expected the name of an index, in \"double quotes\" if it has odd characters");
        }
        Ok(n)
    }

    /// A pattern of `LIKE`, as ES|QL has it.
    fn like(&mut self) -> Res<String> {
        let at = self.l.at()?;
        let p = self.l.string_value()?;
        let braces = self.l.is_op("{")? && {
            self.l.take()?;
            true
        };
        let mut escape = None;
        if braces || self.l.is_word("escape")? {
            self.l.need_word("escape")?;
            let e = self.l.string_value()?;
            let mut it = e.chars();
            escape = match (it.next(), it.next()) {
                (Some(c), None) if !"%_*".contains(c) => Some(c),
                _ => {
                    return self
                        .l
                        .fail(at, format!("{e:?} is not one character that can be used as an escape"))
                }
            };
        }
        if braces {
            self.l.need_op("}")?;
        }
        let mut out = String::new();
        let mut it = p.chars();
        while let Some(c) = it.next() {
            match c {
                c if Some(c) == escape => match it.next() {
                    Some(c) if "%_".contains(c) || Some(c) == escape => {
                        if "*?\\".contains(c) {
                            out.push('\\');
                        }
                        out.push(c);
                    }
                    _ => {
                        return self.l.fail(
                            at,
                            format!(
                                "Pattern [{p}] is invalid: escape character can only escape itself, % and _"
                            ),
                        )
                    }
                },
                '%' => out.push('*'),
                '_' => out.push('?'),
                '*' | '?' | '\\' => {
                    out.push('\\');
                    out.push(c);
                }
                c => out.push(c),
            }
        }
        Ok(out)
    }

    fn select(&mut self) -> Res<Vec<Cmd>> {
        if self.l.depth >= DEPTH {
            return self.l.fail(self.l.pos, "the query is nested too deeply");
        }
        self.l.depth += 1;
        let cmds = if self.l.op("(")? {
            let l = self.select()?;
            self.l.need_op(")")?;
            l
        } else {
            self.alias.push(None);
            let l = self.select_in()?;
            self.alias.pop();
            l
        };
        self.l.depth -= 1;
        Ok(cmds)
    }

    fn select_in(&mut self) -> Res<Vec<Cmd>> {
        self.l.need_word("select")?;
        let top = self.l.is_word("top")?.then(|| self.l.take()).transpose()?;
        let mut limit = if top.is_some() { Some(self.l.number()?) } else { None };
        let distinct = self.l.word("distinct")?;
        if !distinct {
            self.l.word("all")?;
        }
        let mut items = vec![self.item()?];
        while self.l.op(",")? {
            items.push(self.item()?);
            if items.len() > COLUMNS {
                return self.l.fail(self.l.last, format!("a query cannot have more than {COLUMNS} columns"));
            }
        }
        let mut cmds = Vec::new();
        let mut tables = Vec::new();
        if self.l.word("from")? {
            let start = self.l.at()?;
            if self.l.is_op("(")? {
                cmds = self.select()?;
            } else {
                self.l.word("frozen")?;
                let indices = self.table()?;
                tables.push(indices.clone());
                cmds.push(Cmd::From { indices, metadata: vec![], at: self.l.since(start) });
            }
            let alias = self.alias()?;
            if let Some(a) = self.alias.last_mut() {
                *a = alias;
            }
            let at = self.l.at()?;
            for w in ["join", "inner", "left", "right", "full", "natural", "cross"] {
                if self.l.is_word(w)? {
                    return self.l.fail(at, "SQL cannot join here, LOOKUP JOIN of ES|QL can");
                }
            }
            if self.l.is_op(",")? {
                let m = "a query is about one table, which can be several indices: \"a,b*\" in double quotes";
                return self.l.fail(at, m);
            }
            if self.l.is_word("pivot")? {
                return self.l.fail(at, "PIVOT is not supported, use GROUP BY with CASE or IIF");
            }
        } else {
            cmds.push(Cmd::Row(vec![]));
        }
        let first = matches!(cmds.first(), Some(Cmd::From { .. })) && cmds.len() == 1;
        let cond = if self.l.word("where")? { Some(self.expr()?) } else { None };
        let mut by = Vec::new();
        let grouped = self.l.words(&["group", "by"])?;
        if grouped {
            self.l.word("all")?;
            by.push(self.expr()?);
            while self.l.op(",")? {
                by.push(self.expr()?);
            }
        }
        let mut having = if self.l.word("having")? { Some(self.expr()?) } else { None };
        let mut orders = Vec::new();
        if self.l.words(&["order", "by"])? {
            loop {
                let node = self.expr()?;
                let desc = self.l.word("desc")?;
                if !desc {
                    self.l.word("asc")?;
                }
                let mut nulls = None;
                if self.l.word("nulls")? {
                    nulls = Some(self.l.word("first")?);
                    if nulls == Some(false) {
                        self.l.need_word("last")?;
                    }
                }
                orders.push((Order { node, desc, nulls_first: false }, nulls));
                if !self.l.op(",")? {
                    break;
                }
            }
        }
        let braces = self.l.op("{")?;
        if braces || self.l.is_word("limit")? {
            let at = self.l.at()?;
            self.l.need_word("limit")?;
            if top.is_some() {
                return self.l.fail(at, "TOP and LIMIT are not allowed in the same query");
            }
            if !self.l.word("all")? {
                limit = Some(self.l.number()?);
            }
            if braces {
                self.l.need_op("}")?;
            }
        }
        let at = self.l.at()?;
        for (w, m) in [
            ("offset", "OFFSET is not supported, a cursor reads the next rows"),
            ("union", "UNION is not supported, \"a,b\" in double quotes reads several indices"),
        ] {
            if self.l.is_word(w)? {
                return self.l.fail(at, m);
            }
        }

        // Names of this table are the same without it.
        let own = self.alias.last().cloned().flatten();
        let mut all: Vec<&mut Node> = items.iter_mut().map(|i| &mut i.node).collect();
        all.extend(by.iter_mut().chain(&mut having));
        all.extend(orders.iter_mut().map(|o| &mut o.0.node));
        let mut cond = cond;
        all.extend(&mut cond);
        let mut wanted: Vec<&str> = Vec::new();
        for n in all {
            if let Some(a) = &own {
                strip(n, a);
            }
            n.walk(&mut |n| {
                if let Kind::Name(n) = &n.kind {
                    let known = ["_id", "_index", "_score", "_source", "_version", "_ignored"];
                    wanted.extend(known.iter().find(|k| *k == n).filter(|_| first));
                }
            });
        }
        if let (true, Some(Cmd::From { metadata, .. })) = (first, cmds.first_mut()) {
            wanted.sort_unstable();
            wanted.dedup();
            *metadata = wanted.into_iter().map(Into::into).collect();
        }
        self.build(cmds, tables, items, cond, by, having, orders, limit, distinct)
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        &self,
        mut cmds: Vec<Cmd>,
        tables: Vec<String>,
        mut items: Vec<Item>,
        cond: Option<Node>,
        by: Vec<Node>,
        having: Option<Node>,
        orders: Vec<(Order, Option<bool>)>,
        limit: Option<usize>,
        distinct: bool,
    ) -> Res<Vec<Cmd>> {
        for i in &mut items {
            if let Kind::Name(n) = &i.node.kind {
                i.label = n.clone();
            }
        }
        let is_star = |n: &Node| matches!(&n.kind, Kind::Name(n) if n.contains('*'));
        let aliases: HashMap<String, Node> =
            items.iter().filter_map(|i| Some((i.alias.clone()?, i.node.clone()))).collect();
        let known = items.iter().filter_map(|i| Some(Named { name: i.alias.clone()?, node: i.node.clone() }));
        cmds.push(Cmd::Known { aliases: known.filter(|n| !has_agg(&n.node)).collect(), tables });
        if let Some(c) = cond {
            cmds.push(Cmd::Where(found(c, false)));
        }
        // `ORDER BY 2` is about what is selected second.
        let nth = |n: &Node, what: &str| -> Res<Option<Node>> {
            let Kind::Lit(Val::Int(i), _) = &n.kind else { return Ok(None) };
            match usize::try_from(*i - 1).ok().and_then(|i| items.get(i)) {
                Some(i) if !is_star(&i.node) => self.copy(&i.node).map(Some),
                _ => {
                    let m = format!(
                        "Invalid ordinal [{i}] specified in [{what}] (valid range is [1, {}])",
                        items.len()
                    );
                    self.l.fail(n.at.start, m)
                }
            }
        };
        let having = having.map(|h| self.named(&h, &aliases)).transpose()?;
        // A column wins over another name for something that is made of it.
        let itself = |n: &str, of: &Node| {
            let mut found = false;
            of.walk(&mut |x| found |= matches!(&x.kind, Kind::Name(x) if x == n));
            found
        };
        let mut others = aliases.clone();
        others.retain(|n, node| !itself(n, node));
        let mut keys = Vec::new();
        for k in &by {
            keys.push(match nth(k, "GROUP BY")? {
                Some(n) => n,
                None => self.named(k, &others)?,
            });
        }
        let mut sorts = Vec::new();
        for (o, nulls) in &orders {
            let key = |n: &Node| keys.iter().any(|k| super::bind::same(k, n));
            let node = match nth(&o.node, "ORDER BY")? {
                Some(n) => n,
                None if key(&o.node) => o.node.clone(),
                None => self.named(&o.node, &aliases)?,
            };
            // Groups without a value are the smallest, rows without one the largest.
            let nulls_first = nulls.unwrap_or(o.desc != key(&node));
            sorts.push(Order { node, desc: o.desc, nulls_first });
        }
        let is_agg = |i: &Item| has_agg(&i.node);
        let grouped = !by.is_empty()
            || having.is_some()
            || items.iter().any(is_agg)
            || sorts.iter().any(|o| has_agg(&o.node));
        if !grouped && !distinct {
            if !sorts.is_empty() {
                cmds.push(Cmd::Sort(sorts));
            }
            cmds.extend(limit.map(Cmd::Limit));
            cmds.push(Cmd::Select(
                items.into_iter().map(|i| Named { name: i.alias.unwrap_or(i.label), node: i.node }).collect(),
            ));
            return Ok(cmds);
        }
        if let Some(i) = items.iter().find(|i| is_star(&i.node)) {
            let m = "* cannot be used with GROUP BY, DISTINCT or aggregations, name the columns";
            return self.l.fail(i.node.at.start, m);
        }
        if !grouped {
            keys = items.iter().map(|i| i.node.clone()).collect();
        }
        for k in &keys {
            if has_agg(k) {
                return self.l.fail(k.at.start, "Cannot use an aggregate for grouping");
            }
        }
        let mut computed: Vec<Named> = Vec::new();
        for (n, i) in items.iter().enumerate() {
            computed.push(Named { name: hidden('s', n), node: i.node.clone() });
        }
        let mut order = Vec::new();
        for (n, o) in sorts.into_iter().enumerate() {
            let node = Node::name(o.node.at, hidden('o', n));
            computed.push(Named { name: hidden('o', n), node: o.node });
            order.push(Order { node, ..o });
        }
        if let Some(h) = &having {
            computed.push(Named { name: hidden('h', 0), node: h.clone() });
        }
        let groups: Vec<Named> =
            keys.into_iter().enumerate().map(|(n, node)| Named { name: hidden('g', n), node }).collect();
        if order.is_empty() {
            // Groups come in some order that is the same every time.
            let key = |g: &Named| Order {
                node: Node::name(g.node.at, g.name.clone()),
                desc: false,
                nulls_first: true,
            };
            order.extend(groups.iter().map(key));
        }
        cmds.push(Cmd::Stats { aggs: computed.clone(), by: groups });
        if let Some(h) = &having {
            cmds.push(Cmd::Where(Node::name(h.at, hidden('h', 0))));
        }
        if grouped && distinct {
            let l = computed.iter().filter(|c| c.name != hidden('h', 0));
            let l = l
                .map(|c| Named { name: c.name.clone(), node: Node::name(c.node.at, c.name.clone()) })
                .collect();
            order.retain(|o| matches!(&o.node.kind, Kind::Name(n) if !n.starts_with("\u{1}g")));
            cmds.push(Cmd::Stats { aggs: vec![], by: l });
        }
        if !order.is_empty() {
            cmds.push(Cmd::Sort(order));
        }
        cmds.extend(limit.map(Cmd::Limit));
        let show = |(n, i): (usize, Item)| Named {
            name: i.alias.unwrap_or(i.label),
            node: Node::name(i.node.at, hidden('s', n)),
        };
        cmds.push(Cmd::Select(items.into_iter().enumerate().map(show).collect()));
        Ok(cmds)
    }

    fn item(&mut self) -> Res<Item> {
        let start = self.l.at()?;
        if self.l.op("*")? {
            return Ok(Item { node: Node::name(self.l.since(start), "*"), alias: None, label: "*".into() });
        }
        let node = self.expr()?;
        let label = self.l.text[start..self.l.last].to_string();
        Ok(Item { node, alias: self.alias()?, label })
    }

    /// Another name, with or without `AS`.
    fn alias(&mut self) -> Res<Option<String>> {
        let must = self.l.word("as")?;
        match self.l.peek()?.clone() {
            Tok::Quoted(s) => {
                self.l.take()?;
                Ok(Some(s))
            }
            Tok::Word(w) if must || !RESERVED.contains(&w.to_ascii_lowercase().as_str()) => {
                self.l.take()?;
                Ok(Some(w))
            }
            _ if must => self.l.unexpected("a name"),
            _ => Ok(None),
        }
    }

    fn expr(&mut self) -> Res<Node> {
        let depth = self.l.depth;
        if depth >= DEPTH {
            return self.l.fail(self.l.pos, "the query is nested too deeply");
        }
        self.l.depth += 1;
        let r = self.or();
        self.l.depth = depth;
        r
    }

    fn or(&mut self) -> Res<Node> {
        let mut l = vec![self.and()?];
        while self.l.word("or")? {
            l.push(self.and()?);
        }
        Ok(super::esql::joined("or", l))
    }

    fn and(&mut self) -> Res<Node> {
        let mut l = vec![self.not()?];
        while self.l.word("and")? {
            l.push(self.not()?);
        }
        Ok(super::esql::joined("and", l))
    }

    fn not(&mut self) -> Res<Node> {
        let start = self.l.at()?;
        let mut not = false;
        while self.l.word("not")? {
            not = !not;
        }
        let e = self.comparison()?;
        Ok(if not { Node::call(self.l.since(start), "not", vec![e]) } else { e })
    }

    fn comparison(&mut self) -> Res<Node> {
        let start = self.l.at()?;
        let a = self.sum()?;
        if let Some(o) = self.l.one_of(&["=", "==", "!=", "<>", "<=>", "<=", ">=", "<", ">"])? {
            let b = self.sum()?;
            let o = match o {
                "=" => "==",
                "<>" => "!=",
                o => o,
            };
            return Ok(Node::call(self.l.since(start), o, vec![a, b]));
        }
        if self.l.word("is")? {
            let not = self.l.word("not")?;
            self.l.need_word("null")?;
            return Ok(Node::call(self.l.since(start), if not { "is_not_null" } else { "is_null" }, vec![a]));
        }
        let not = self.l.word("not")?;
        let e = if self.l.word("between")? {
            let low = self.sum()?;
            self.l.need_word("and")?;
            let high = self.sum()?;
            Node::call(self.l.since(start), "is between", vec![a, low, high])
        } else if self.l.word("in")? {
            self.l.need_op("(")?;
            if self.l.is_word("select")? {
                let at = self.l.at()?;
                return self.l.fail(at, "IN query not supported yet");
            }
            let mut l = vec![a, self.expr()?];
            while self.l.op(",")? {
                l.push(self.expr()?);
            }
            self.l.need_op(")")?;
            Node::call(self.l.since(start), "in", l)
        } else if self.l.word("like")? {
            let at = self.l.at()?;
            let p = self.like()?;
            let p = Node::lit(self.l.since(at), Val::str(p), Ty::Keyword);
            Node::call(self.l.since(start), "like", vec![a, p])
        } else if self.l.word("rlike")? {
            let at = self.l.at()?;
            let p = self.l.string_value()?;
            let p = Node::lit(self.l.since(at), Val::str(p), Ty::Keyword);
            Node::call(self.l.since(start), "rlike", vec![a, p])
        } else if not {
            return self.l.unexpected("BETWEEN, IN, LIKE or RLIKE");
        } else {
            return Ok(a);
        };
        Ok(if not { Node::call(self.l.since(start), "not", vec![e]) } else { e })
    }

    fn sum(&mut self) -> Res<Node> {
        let start = self.l.at()?;
        let mut a = self.product()?;
        while let Some(o) = self.l.one_of(&["+", "-", "||"])? {
            self.l.link()?;
            let b = self.product()?;
            a = Node::call(self.l.since(start), if o == "||" { "concat" } else { o }, vec![a, b]);
        }
        Ok(a)
    }

    fn product(&mut self) -> Res<Node> {
        let start = self.l.at()?;
        let mut a = self.unary()?;
        while let Some(o) = self.l.one_of(&["*", "/", "%"])? {
            self.l.link()?;
            let b = self.unary()?;
            a = Node::call(self.l.since(start), o, vec![a, b]);
        }
        Ok(a)
    }

    fn unary(&mut self) -> Res<Node> {
        let start = self.l.at()?;
        let mut minus = false;
        while let Some(o) = self.l.one_of(&["-", "+"])? {
            minus ^= o == "-";
        }
        if !minus {
            return self.cast();
        }
        // The smallest number has no positive counterpart.
        let number = match self.l.peek()?.clone() {
            Tok::Int(s) => Some((s, true)),
            Tok::Dec(s) => Some((s, false)),
            _ => None,
        };
        if let Some((s, is_whole)) = number {
            self.l.take()?;
            let at = self.l.since(start);
            let n = if is_whole { whole(&s, at, true) } else { real(&s, at, true) };
            return self.casts(n, start);
        }
        let e = self.cast()?;
        Ok(Node::call(self.l.since(start), "neg", vec![e]))
    }

    fn cast(&mut self) -> Res<Node> {
        let start = self.l.at()?;
        let e = self.primary()?;
        self.casts(e, start)
    }

    fn casts(&mut self, mut e: Node, start: usize) -> Res<Node> {
        while self.l.op("::")? {
            self.l.link()?;
            let (t, at) = self.type_name()?;
            e = self.to_type(e, &t, at, start)?;
        }
        Ok(e)
    }

    fn type_name(&mut self) -> Res<(String, usize)> {
        match self.l.take()? {
            (Tok::Word(w), at) => {
                // `VARCHAR(20)` is no other type.
                if self.l.op("(")? {
                    self.l.number()?;
                    self.l.need_op(")")?;
                }
                Ok((w, at.start))
            }
            (_, at) => self.l.fail(at.start, "expected the name of a type"),
        }
    }

    fn to_type(&self, e: Node, name: &str, at: usize, start: usize) -> Res<Node> {
        let lower = name.to_ascii_lowercase();
        let short = lower.strip_prefix("sql_").unwrap_or(&lower);
        let (ty, label) = match short {
            "boolean" | "bool" | "bit" => (Ty::Bool, None),
            "tinyint" | "byte" => (Ty::Int, Some("byte")),
            "smallint" | "short" => (Ty::Int, Some("short")),
            "integer" | "int" => (Ty::Int, Some("integer")),
            "bigint" | "long" => (Ty::Long, Some("long")),
            "unsigned_long" => (Ty::Unsigned, None),
            "real" | "float4" => (Ty::Double, Some("float")),
            "float" => (Ty::Double, Some("float")),
            "half_float" => (Ty::Double, Some("half_float")),
            "scaled_float" | "decimal" | "numeric" => (Ty::Double, Some("scaled_float")),
            "double" | "float8" => (Ty::Double, Some("double")),
            "keyword" => (Ty::Keyword, None),
            "varchar" | "string" | "char" | "longvarchar" | "wvarchar" | "text" => {
                (Ty::Keyword, Some("text"))
            }
            "timestamp" | "datetime" => (Ty::Date, None),
            "date" => (Ty::Date, Some("date")),
            "ip" => (Ty::Ip, None),
            "version" => (Ty::Version, None),
            "geo_point" => (Ty::Point, None),
            "geo_shape" => (Ty::Shape, None),
            _ => return self.l.fail(at, format!("Does not recognize type [{name}]")),
        };
        let at = self.l.since(start);
        let mut n = Node { at, kind: Kind::Cast(e.into(), ty) };
        if label == Some("date") {
            n = Node::call(at, "date_trunc", vec![day(at), n]);
        }
        Ok(typed(n, label))
    }

    fn string(&mut self) -> Res<Node> {
        let at = self.l.at()?;
        let s = self.l.string_value()?;
        Ok(Node::lit(self.l.since(at), Val::str(s), Ty::Keyword))
    }

    fn name(&mut self) -> Res<Node> {
        let start = self.l.at()?;
        let mut out = String::new();
        loop {
            match self.l.take()? {
                (Tok::Word(w) | Tok::Quoted(w), _) => out.push_str(&w),
                (Tok::Op("*"), _) if !out.is_empty() => {
                    out.push('*');
                    return Ok(Node::name(self.l.since(start), out));
                }
                (t, at) => {
                    let what = &self.l.text[at.start..at.end];
                    let what = if t == Tok::End { "<EOF>" } else { what };
                    return self.l.fail(at.start, format!("mismatched input '{what}' expecting a name"));
                }
            }
            if !self.l.op(".")? {
                return Ok(Node::name(self.l.since(start), out));
            }
            out.push('.');
        }
    }

    fn primary(&mut self) -> Res<Node> {
        let start = self.l.at()?;
        match self.l.peek()?.clone() {
            Tok::Int(s) => {
                let (_, at) = self.l.take()?;
                Ok(whole(&s, at, false))
            }
            Tok::Dec(s) => {
                let (_, at) = self.l.take()?;
                Ok(real(&s, at, false))
            }
            Tok::Str(_) => self.string(),
            Tok::Param(p, _) => {
                let (_, at) = self.l.take()?;
                let p = self.l.param(&p, at.start)?;
                Ok(Node::lit(at, p.value, p.ty))
            }
            Tok::Op("(") => {
                self.l.take()?;
                if self.l.is_word("select")? {
                    let at = self.l.at()?;
                    return self.l.fail(at, "a query is only allowed after FROM");
                }
                let e = self.expr()?;
                self.l.need_op(")")?;
                Ok(Node { at: self.l.since(start), ..e })
            }
            Tok::Op("{") => {
                self.l.take()?;
                let n = self.braces(start)?;
                self.l.need_op("}")?;
                Ok(Node { at: self.l.since(start), ..n })
            }
            Tok::Word(w) => self.word(&w, start),
            Tok::Quoted(_) => self.name(),
            _ => self.l.unexpected("an expression"),
        }
    }

    /// What drivers write: `{d '2024-01-01'}` and so on.
    fn braces(&mut self, start: usize) -> Res<Node> {
        if self.l.word("fn")? {
            return self.primary();
        }
        for (w, t) in [("d", "date"), ("ts", "timestamp"), ("guid", "varchar")] {
            if self.l.word(w)? {
                let s = self.string()?;
                return self.to_type(s, t, start, start);
            }
        }
        self.l.unexpected("d, ts, fn or guid")
    }

    fn word(&mut self, w: &str, start: usize) -> Res<Node> {
        let lower = w.to_ascii_lowercase();
        let lit = |p: &mut Self, v, ty| {
            p.l.take()?;
            Ok(Node::lit(p.l.since(start), v, ty))
        };
        match lower.as_str() {
            "null" => return lit(self, Val::Null, Ty::Null),
            "true" | "false" => return lit(self, Val::Bool(lower == "true"), Ty::Bool),
            "case" => {
                self.l.take()?;
                return self.case(start);
            }
            "interval" => {
                self.l.take()?;
                return self.interval(start);
            }
            "select" | "from" | "where" => return self.l.unexpected("an expression"),
            _ => {}
        }
        if self.l.then("(")? {
            self.l.take()?;
            self.l.need_op("(")?;
            return self.function(lower, start);
        }
        // These need no brackets.
        let bare = matches!(lower.as_str(), "current_date" | "current_timestamp" | "current_time");
        if bare && !self.l.then(".")? {
            self.l.take()?;
            return self.finish(lower, vec![], start);
        }
        self.name()
    }

    fn case(&mut self, start: usize) -> Res<Node> {
        let of = if self.l.is_word("when")? { None } else { Some(self.expr()?) };
        let mut l = Vec::new();
        while self.l.word("when")? {
            let c = self.expr()?;
            l.push(match &of {
                Some(o) => Node::call(c.at, "==", vec![self.copy(o)?, c]),
                None => c,
            });
            self.l.need_word("then")?;
            l.push(self.expr()?);
        }
        if l.is_empty() {
            return self.l.unexpected("WHEN");
        }
        if self.l.word("else")? {
            l.push(self.expr()?);
        }
        self.l.need_word("end")?;
        Ok(Node::call(self.l.since(start), "case", l))
    }

    /// `INTERVAL 1 DAY`, `INTERVAL '1-2' YEAR TO MONTH`.
    fn interval(&mut self, start: usize) -> Res<Node> {
        let mut minus = false;
        while let Some(o) = self.l.one_of(&["-", "+"])? {
            minus ^= o == "-";
        }
        let (t, at) = self.l.take()?;
        let mut text = match t {
            Tok::Int(s) | Tok::Dec(s) | Tok::Str(s) => s,
            Tok::Param(p, _) => self.l.param(&p, at.start)?.value.text(Ty::Keyword, crate::dates::Zone::UTC),
            _ => return self.l.fail(at.start, "expected how long an INTERVAL is"),
        };
        if let Some(s) = text.trim().strip_prefix('-') {
            minus = !minus;
            text = s.to_string();
        }
        const UNITS: [&str; 6] = ["year", "month", "day", "hour", "minute", "second"];
        let from = one_of(&mut self.l, &UNITS)?;
        let to = if self.l.word("to")? { one_of(&mut self.l, &UNITS)? } else { from };
        let bad = |p: &Self| p.l.fail(at.start, format!("Invalid interval value [{text}]"));
        if to < from || (from < 2) != (to < 2) {
            return bad(self);
        }
        // The numbers of the units, whatever is between them.
        let parts: Vec<&str> = text.trim().split([' ', '-', ':']).collect();
        if parts.len() != to - from + 1 {
            return bad(self);
        }
        let (mut months, mut ms) = (0i64, 0i64);
        for (u, p) in (from..=to).zip(parts) {
            let (whole, rest) = p.split_once('.').filter(|_| u == 5).unwrap_or((p, ""));
            let Ok(n) = whole.parse::<i64>() else { return bad(self) };
            let more = format!("{rest:0<3}");
            let Some(Ok(more)) = more.get(..3).map(str::parse::<i64>) else { return bad(self) };
            let size = [12, 1, DAY, 3_600_000, 60_000, 1000][u];
            let Some(n) = n.checked_mul(size).filter(|n| *n < 1 << 52) else { return bad(self) };
            if u < 2 {
                months += n;
            } else {
                ms += n + more;
            }
        }
        let sign = if minus { -1 } else { 1 };
        let Ok(m) = i32::try_from(months * sign) else { return bad(self) };
        let at = self.l.since(start);
        // As Elasticsearch calls them.
        let label = match (UNITS[from], UNITS[to]) {
            ("year", "year") => "interval_year",
            ("month", "month") => "interval_month",
            ("year", _) => "interval_year_to_month",
            ("day", "day") => "interval_day",
            ("day", "hour") => "interval_day_to_hour",
            ("day", "minute") => "interval_day_to_minute",
            ("day", _) => "interval_day_to_second",
            ("hour", "hour") => "interval_hour",
            ("hour", "minute") => "interval_hour_to_minute",
            ("hour", _) => "interval_hour_to_second",
            ("minute", "minute") => "interval_minute",
            ("minute", _) => "interval_minute_to_second",
            _ => "interval_second",
        };
        let ty = if from < 3 { Ty::Period } else { Ty::Duration };
        Ok(typed(Node::lit(at, Val::Span(m, ms * sign), ty), Some(label)))
    }

    /// After `NAME(`.
    fn function(&mut self, name: String, start: usize) -> Res<Node> {
        match name.as_str() {
            "cast" | "convert" => {
                let e = self.expr()?;
                if name == "cast" {
                    self.l.need_word("as")?;
                } else {
                    self.l.need_op(",")?;
                }
                let (t, at) = self.type_name()?;
                self.l.need_op(")")?;
                return self.to_type(e, &t, at, start);
            }
            "extract" => {
                let (t, at) = self.l.take()?;
                let Tok::Word(w) = t else {
                    return self.l.fail(at.start, "expected a part of a date such as YEAR");
                };
                self.l.need_word("from")?;
                let e = self.expr()?;
                self.l.need_op(")")?;
                let lower = w.to_ascii_lowercase();
                let part = PARTS.iter().find(|p| p.0 == lower).map_or(lower.as_str(), |p| p.1);
                let part = match super::funcs::part(part, 0, crate::dates::Zone::UTC) {
                    Some(_) => Node::lit(at, Val::str(part), Ty::Keyword),
                    None => {
                        return self.l.fail(
                            at.start,
                            format!("Invalid datetime field [{w}]. Use any datetime function."),
                        )
                    }
                };
                return Ok(typed(
                    Node::call(self.l.since(start), "date_extract", vec![part, e]),
                    Some("integer"),
                ));
            }
            _ => {}
        }
        let mut l = Vec::new();
        let mut distinct = false;
        if !self.l.op(")")? {
            distinct = self.l.word("distinct")?;
            if !distinct && aggs::find(&name).is_some() {
                self.l.word("all")?;
            }
            loop {
                let at = self.l.at()?;
                if self.l.op("*")? {
                    l.push(Node { at: self.l.since(at), kind: Kind::Star });
                } else {
                    l.push(self.expr()?);
                }
                if !self.l.op(",")? {
                    break;
                }
            }
            self.l.need_op(")")?;
        }
        if distinct {
            return match name.as_str() {
                "count" => Ok(Node::call(self.l.since(start), "count_distinct", l)),
                // The same without it.
                "min" | "max" => Ok(Node::call(self.l.since(start), &name, l)),
                _ => self.l.fail(start, format!("{}(DISTINCT ..) is not supported", name.to_uppercase())),
            };
        }
        self.finish(name, l, start)
    }

    /// The functions of SQL as those that there are.
    fn finish(&mut self, name: String, mut l: Vec<Node>, start: usize) -> Res<Node> {
        let at = self.l.since(start);
        let n = l.len();
        let call = |f: &str, l: Vec<Node>| Ok(Node::call(at, f, l));
        let count = |p: &Self, ok: std::ops::RangeInclusive<usize>| -> Res<()> {
            if ok.contains(&n) {
                return Ok(());
            }
            let (a, b) = (ok.start(), ok.end());
            let want = if a == b { format!("{a}") } else { format!("{a} to {b}") };
            p.l.fail(start, format!("error building [{name}]: expects {want} arguments"))
        };
        // One that is only another name.
        if let Some((_, f)) = SAME.iter().find(|x| x.0 == name) {
            return call(f, l);
        }
        if let Some((_, p)) = PARTS.iter().find(|x| x.0 == name) {
            count(self, 1..=1)?;
            l.insert(0, Node::lit(at, Val::str(p), Ty::Keyword));
            return Ok(typed(Node::call(at, "date_extract", l), Some("integer")));
        }
        match name.as_str() {
            "current_date" | "curdate" | "today" => {
                count(self, 0..=1)?;
                Ok(typed(Node::call(at, "today", vec![]), Some("date")))
            }
            "current_timestamp" | "now" => {
                // How exact it is to be.
                count(self, 0..=1)?;
                call("now", vec![])
            }
            "current_time" | "curtime" | "time_parse" => {
                self.l.fail(start, format!("[{name}]: there is no type for a time without a date"))
            }
            "database" | "user" => {
                count(self, 0..=0)?;
                let v = if name == "user" { self.about.user } else { Some(self.about.cluster) };
                Ok(Node::lit(at, v.map_or(Val::Null, Val::str), Ty::Keyword))
            }
            "score" => {
                count(self, 0..=0)?;
                Ok(typed(Node::name(at, "_score"), Some("float")))
            }
            "match" => {
                count(self, 2..=3)?;
                call("match_sql", l)
            }
            "query" => call("query", l),
            "iif" => {
                count(self, 2..=3)?;
                call("case", l)
            }
            "length" => {
                count(self, 1..=1)?;
                let trimmed = Node::call(at, "rtrim", l);
                call("length", vec![trimmed])
            }
            "locate" | "position" => {
                count(self, 2..=if name == "locate" { 3 } else { 2 })?;
                l.swap(0, 1);
                call("locate", l)
            }
            "concat" => {
                // Nothing adds nothing.
                let empty = Node::lit(at, Val::str(""), Ty::Keyword);
                let one = |n: Node| Node::call(n.at, "coalesce", vec![n, empty.clone()]);
                call("concat", l.into_iter().map(one).collect())
            }
            "ceil" | "ceiling" | "floor" => {
                count(self, 1..=1)?;
                let f = if name == "floor" { "floor" } else { "ceil" };
                Ok(Node { at, kind: Kind::Cast(Node::call(at, f, l).into(), Ty::Long) })
            }
            "sign" | "signum" => {
                count(self, 1..=1)?;
                Ok(Node { at, kind: Kind::Cast(Node::call(at, "signum", l).into(), Ty::Int) })
            }
            "date_part" | "datepart" => {
                count(self, 2..=2)?;
                Ok(typed(Node::call(at, "date_extract", l), Some("integer")))
            }
            "histogram" => {
                count(self, 2..=2)?;
                call("bucket", l)
            }
            "date_trunc" | "datetrunc" => {
                count(self, 2..=2)?;
                let Kind::Lit(Val::Str(u), _) = &l[0].kind else {
                    return self
                        .l
                        .fail(l[0].at.start, format!("first argument of [{name}] must be a constant"));
                };
                // Those are made of years.
                let long = [
                    ("millennium", 1000),
                    ("millennia", 1000),
                    ("century", 100),
                    ("centuries", 100),
                    ("decade", 10),
                    ("decades", 10),
                ];
                if let Some((_, n)) = long.iter().find(|x| u.eq_ignore_ascii_case(x.0)) {
                    let word = |s: &str| Node::lit(at, Val::str(s), Ty::Keyword);
                    let year = Node::call(at, "date_extract", vec![word("year"), self.copy(&l[1])?]);
                    let more = Node::call(at, "%", vec![year, Node::lit(at, Val::Int(*n), Ty::Int)]);
                    let start = Node::call(
                        at,
                        "date_trunc",
                        vec![Node::lit(at, Val::Span(12, 0), Ty::Period), l.remove(1)],
                    );
                    return call("date_add", vec![word("year"), Node::call(at, "neg", vec![more]), start]);
                }
                let Some((m, ms)) = unit(u) else {
                    return self.l.fail(l[0].at.start, format!("first argument of [{name}] cannot be [{u}]"));
                };
                l[0] = Node::lit(l[0].at, Val::Span(m, ms), Ty::Period);
                call("date_trunc", l)
            }
            "datetime_format" | "date_format" | "to_char" | "format" => {
                count(self, 2..=2)?;
                l.swap(0, 1);
                if name != "datetime_format" {
                    let Kind::Lit(Val::Str(p), _) = &l[0].kind else {
                        return self
                            .l
                            .fail(l[0].at.start, format!("second argument of [{name}] must be a constant"));
                    };
                    let Some(p) = pattern(&name, p) else {
                        return self.l.fail(l[0].at.start, format!("[{p}] has a part that [{name}] does not support here, DATETIME_FORMAT has more"));
                    };
                    l[0] = Node::lit(l[0].at, Val::str(p), Ty::Keyword);
                }
                call("date_format", l)
            }
            "datetime_parse" | "date_parse" => {
                count(self, 2..=2)?;
                l.swap(0, 1);
                let d = Node::call(at, "date_parse", l);
                if name == "datetime_parse" {
                    return Ok(d);
                }
                Ok(typed(Node::call(at, "date_trunc", vec![day(at), d]), Some("date")))
            }
            "first" | "first_value" | "last" | "last_value" => {
                count(self, 1..=2)?;
                if n == 1 {
                    l.push(self.copy(&l[0])?);
                }
                call(if name.starts_with('f') { "first" } else { "last" }, l)
            }
            "percentile" | "percentile_rank" => {
                // How to estimate it is up to the server.
                count(self, 2..=4)?;
                l.truncate(2);
                call(&name, l)
            }
            "st_aswkt" | "st_astext" => {
                count(self, 1..=1)?;
                Ok(Node { at, kind: Kind::Cast(l.remove(0).into(), Ty::Keyword) })
            }
            "st_wkttosql" | "st_geomfromtext" => {
                count(self, 1..=1)?;
                Ok(Node { at, kind: Kind::Cast(l.remove(0).into(), Ty::Point) })
            }
            _ => call(&name, l),
        }
    }
}

/// The number of a unit, of which there can be several.
fn one_of(l: &mut Lexer<'_>, units: &[&str]) -> Res<usize> {
    let (t, at) = l.take()?;
    let Tok::Word(w) = &t else { return l.fail(at.start, "expected a unit such as DAY") };
    let w = w.to_ascii_lowercase();
    match units.iter().position(|u| *u == w || w.strip_suffix('s') == Some(u)) {
        Some(n) => Ok(n),
        None => l.fail(at.start, format!("expected a unit such as DAY, not [{w}]")),
    }
}

fn typed(n: Node, label: Option<&'static str>) -> Node {
    match label {
        Some(l) => Node { at: n.at, kind: Kind::Typed(n.into(), l) },
        None => n,
    }
}

fn day(at: Span) -> Node {
    Node::lit(at, Val::Span(0, DAY), Ty::Period)
}

/// Removes the name of the table before names.
fn strip(n: &mut Node, table: &str) {
    match &mut n.kind {
        Kind::Name(x) => {
            if let Some(r) = x.strip_prefix(table).and_then(|r| r.strip_prefix('.')) {
                *x = r.to_string();
            }
        }
        Kind::Call(_, l) => l.iter_mut().for_each(|n| strip(n, table)),
        Kind::Cast(e, _) | Kind::Typed(e, _) => strip(e, table),
        Kind::Only(a, b) => {
            strip(a, table);
            strip(b, table);
        }
        Kind::Lit(..) | Kind::Star => {}
    }
}

/// Months and milliseconds of what dates can be cut to.
fn unit(u: &str) -> Option<(i32, i64)> {
    Some(match u.to_ascii_lowercase().as_str() {
        "year" | "years" | "yyyy" | "yy" => (12, 0),
        "quarter" | "quarters" | "qq" | "q" => (3, 0),
        "month" | "months" | "mm" | "m" => (1, 0),
        "week" | "weeks" | "wk" | "ww" => (0, 7 * DAY),
        "day" | "days" | "dd" | "d" => (0, DAY),
        "hour" | "hours" | "hh" => (0, 3_600_000),
        "minute" | "minutes" | "mi" | "n" => (0, 60_000),
        "second" | "seconds" | "ss" | "s" => (0, 1000),
        "millisecond" | "milliseconds" | "ms" => (0, 1),
        _ => return None,
    })
}

/// Other names for functions.
const SAME: [(&str, &str); 27] = [
    ("ucase", "to_upper"),
    ("upper", "to_upper"),
    ("lcase", "to_lower"),
    ("lower", "to_lower"),
    ("char_length", "length"),
    ("character_length", "length"),
    ("octet_length", "byte_length"),
    ("power", "pow"),
    ("degrees", "to_degrees"),
    ("radians", "to_radians"),
    ("trunc", "truncate"),
    ("rand", "random"),
    ("mod", "%"),
    ("dayname", "day_name"),
    ("monthname", "month_name"),
    ("nvl", "coalesce"),
    ("ifnull", "coalesce"),
    ("isnull", "coalesce"),
    ("mad", "median_absolute_deviation"),
    ("stddev_pop", "std_dev"),
    ("var_pop", "variance"),
    ("dateadd", "date_add"),
    ("timestampadd", "date_add"),
    ("timestamp_add", "date_add"),
    ("datediff", "date_diff"),
    ("timestampdiff", "date_diff"),
    ("timestamp_diff", "date_diff"),
];

/// Functions for a part of a date.
const PARTS: [(&str, &str); 33] = [
    ("year", "year"),
    ("quarter", "quarter"),
    ("month", "month"),
    ("month_of_year", "month"),
    ("week", "week"),
    ("week_of_year", "week"),
    ("iso_week_of_year", "isoweek"),
    ("isoweekofyear", "isoweek"),
    ("isoweek", "isoweek"),
    ("iwoy", "isoweek"),
    ("iw", "isoweek"),
    ("day", "day"),
    ("dayofmonth", "day"),
    ("day_of_month", "day"),
    ("dom", "day"),
    ("dayofyear", "doy"),
    ("day_of_year", "doy"),
    ("doy", "doy"),
    ("dayofweek", "dow"),
    ("day_of_week", "dow"),
    ("dow", "dow"),
    ("iso_day_of_week", "isodow"),
    ("isodayofweek", "isodow"),
    ("idayofweek", "isodow"),
    ("isodow", "isodow"),
    ("idow", "isodow"),
    ("hour", "hour"),
    ("hour_of_day", "hour"),
    ("minute", "minute"),
    ("minute_of_hour", "minute"),
    ("minute_of_day", "minute_of_day"),
    ("second", "second"),
    ("second_of_minute", "second"),
];

/// The names of the functions that `SHOW FUNCTIONS` lists.
pub fn functions() -> Vec<(String, &'static str)> {
    let mut l: Vec<(String, &'static str)> = Vec::new();
    for f in [
        "avg",
        "count",
        "first",
        "first_value",
        "last",
        "last_value",
        "max",
        "min",
        "sum",
        "kurtosis",
        "mad",
        "percentile",
        "percentile_rank",
        "skewness",
        "stddev_pop",
        "stddev_samp",
        "sum_of_squares",
        "var_pop",
        "var_samp",
    ] {
        l.push((f.to_uppercase(), "AGGREGATE"));
    }
    l.push(("HISTOGRAM".into(), "GROUPING"));
    for f in ["case", "coalesce", "greatest", "least", "iif", "ifnull", "isnull", "nullif", "nvl"] {
        l.push((f.to_uppercase(), "CONDITIONAL"));
    }
    let math = [
        "abs", "acos", "asin", "atan", "atan2", "cbrt", "ceil", "cos", "cosh", "cot", "degrees", "e", "exp",
        "expm1", "floor", "log", "log10", "pi", "radians", "round", "signum", "sin", "sinh", "sqrt", "tan",
    ];
    let text = [
        "ascii",
        "bit_length",
        "char",
        "concat",
        "insert",
        "left",
        "length",
        "locate",
        "ltrim",
        "position",
        "repeat",
        "replace",
        "right",
        "rtrim",
        "space",
        "starts_with",
        "substring",
        "trim",
    ];
    let more = [
        "cast",
        "ceiling",
        "convert",
        "current_date",
        "date_add",
        "date_diff",
        "datepart",
        "datetrunc",
        "day_name",
        "month_name",
        "random",
        "sign",
        "truncate",
        "current_timestamp",
        "now",
        "today",
        "curdate",
        "date_parse",
        "date_part",
        "date_trunc",
        "datetime_format",
        "datetime_parse",
        "date_format",
        "to_char",
        "format",
        "database",
        "user",
        "st_astext",
        "st_aswkt",
        "st_distance",
        "st_geomfromtext",
        "st_wkttosql",
        "st_x",
        "st_y",
    ];
    let all = math.iter().chain(&text).chain(&more).copied();
    let mut l2: Vec<String> =
        all.chain(SAME.iter().map(|x| x.0)).chain(PARTS.iter().map(|x| x.0)).map(str::to_uppercase).collect();
    l2.retain(|f| !l.iter().any(|x| x.0 == *f));
    l2.sort();
    l2.dedup();
    l.extend(l2.into_iter().map(|f| (f, "SCALAR")));
    l.push(("SCORE".into(), "SCORE"));
    l
}

/// A pattern for dates of MySQL, Postgres or .NET as one of Java. `None` if something in it has no
/// counterpart.
fn pattern(f: &str, p: &str) -> Option<String> {
    const MYSQL: &[(&str, &str)] = &[
        ("%a", "EEE"),
        ("%b", "MMM"),
        ("%c", "M"),
        ("%d", "dd"),
        ("%e", "d"),
        ("%f", "SSSSSS"),
        ("%H", "HH"),
        ("%h", "hh"),
        ("%I", "hh"),
        ("%i", "mm"),
        ("%j", "DDD"),
        ("%k", "H"),
        ("%l", "h"),
        ("%M", "MMMM"),
        ("%m", "MM"),
        ("%p", "a"),
        ("%r", "hh:mm:ss a"),
        ("%S", "ss"),
        ("%s", "ss"),
        ("%T", "HH:mm:ss"),
        ("%W", "EEEE"),
        ("%Y", "yyyy"),
        ("%y", "yy"),
        ("%%", "%"),
    ];
    const POSTGRES: &[(&str, &str)] = &[
        ("YYYY", "yyyy"),
        ("yyyy", "yyyy"),
        ("YY", "yy"),
        ("yy", "yy"),
        ("Month", "MMMM"),
        ("Mon", "MMM"),
        ("MM", "MM"),
        ("mm", "MM"),
        ("DDD", "DDD"),
        ("DD", "dd"),
        ("dd", "dd"),
        ("Day", "EEEE"),
        ("Dy", "EEE"),
        ("HH24", "HH"),
        ("hh24", "HH"),
        ("HH12", "hh"),
        ("hh12", "hh"),
        ("HH", "hh"),
        ("hh", "hh"),
        ("MI", "mm"),
        ("mi", "mm"),
        ("SS", "ss"),
        ("ss", "ss"),
        ("MS", "SSS"),
        ("ms", "SSS"),
        ("US", "SSSSSS"),
        ("AM", "a"),
        ("PM", "a"),
        ("Q", "Q"),
    ];
    const NET: &[(&str, &str)] = &[
        ("yyyy", "yyyy"),
        ("yy", "yy"),
        ("MMMM", "MMMM"),
        ("MMM", "MMM"),
        ("MM", "MM"),
        ("M", "M"),
        ("dddd", "EEEE"),
        ("ddd", "EEE"),
        ("dd", "dd"),
        ("d", "d"),
        ("HH", "HH"),
        ("H", "H"),
        ("hh", "hh"),
        ("h", "h"),
        ("mm", "mm"),
        ("m", "m"),
        ("ss", "ss"),
        ("s", "s"),
        ("ffffff", "SSSSSS"),
        ("fff", "SSS"),
        ("ff", "SS"),
        ("f", "S"),
        ("tt", "a"),
        ("t", "a"),
        ("zzz", "xxx"),
    ];
    let table = match f {
        "date_format" => MYSQL,
        "to_char" => POSTGRES,
        _ => NET,
    };
    let mut out = String::new();
    let mut s = p;
    while let Some(c) = s.chars().next() {
        if let Some((from, to)) = table.iter().find(|t| s.starts_with(t.0)) {
            out.push_str(to);
            s = &s[from.len()..];
            continue;
        }
        match c {
            '%' if f == "date_format" => return None,
            // In MySQL everything else is what it is.
            c if c.is_ascii_alphabetic() && f != "date_format" => return None,
            '\'' => out.push_str("''"),
            c if c.is_ascii_alphabetic() => {
                out.push('\'');
                out.push(c);
                out.push('\'');
            }
            c => out.push(c),
        }
        s = &s[c.len_utf8()..];
    }
    Some(out)
}
