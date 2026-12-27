//! What a query says, before anybody knows which fields there are. Both languages come down to a list
//! of commands, each of which makes one table out of another.

use super::val::{Ty, Val};

/// Where something is in the text of the query.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug)]
pub struct Node {
    pub at: Span,
    pub kind: Kind,
}

#[derive(Clone, Debug)]
pub enum Kind {
    Lit(Val, Ty),
    Name(String),
    /// Functions and operators.
    Call(String, Vec<Node>),
    Cast(Box<Node>, Ty),
    /// What SQL calls the type of something, where that is more than there is here.
    Typed(Box<Node>, &'static str),
    /// What `COUNT(*)` counts.
    Star,
    /// An aggregation of only those rows that fulfill a condition.
    Only(Box<Node>, Box<Node>),
}

impl Node {
    pub fn call(at: Span, name: &str, args: Vec<Node>) -> Node {
        Node { at, kind: Kind::Call(name.into(), args) }
    }

    pub fn lit(at: Span, v: Val, ty: Ty) -> Node {
        Node { at, kind: Kind::Lit(v, ty) }
    }

    pub fn name(at: Span, n: impl Into<String>) -> Node {
        Node { at, kind: Kind::Name(n.into()) }
    }

    /// Calls `f` for this and everything in it, from the outside.
    pub fn walk<'a>(&'a self, f: &mut impl FnMut(&'a Node)) {
        f(self);
        match &self.kind {
            Kind::Call(_, l) => l.iter().for_each(|n| n.walk(f)),
            Kind::Cast(n, _) | Kind::Typed(n, _) => n.walk(f),
            Kind::Only(a, b) => {
                a.walk(f);
                b.walk(f);
            }
            _ => {}
        }
    }
}

/// A column that is computed. Without a name, it is called like its text.
#[derive(Clone, Debug)]
pub struct Named {
    pub name: String,
    pub node: Node,
}

#[derive(Clone, Debug)]
pub struct Order {
    pub node: Node,
    pub desc: bool,
    pub nulls_first: bool,
}

#[derive(Clone, Debug)]
pub enum Cmd {
    From {
        indices: String,
        metadata: Vec<String>,
        at: Span,
    },
    Row(Vec<Named>),
    Info,
    Where(Node),
    Eval(Vec<Named>),
    Stats {
        aggs: Vec<Named>,
        by: Vec<Named>,
    },
    /// Names, which may have a `*` in them.
    Keep(Vec<(String, Span)>),
    Drop(Vec<(String, Span)>),
    /// From, to.
    Rename(Vec<(String, String, Span)>),
    Sort(Vec<Order>),
    Limit(usize),
    Expand(String, Span),
    Dissect {
        input: Node,
        pattern: String,
        between: String,
        at: Span,
    },
    Grok {
        input: Node,
        pattern: String,
        at: Span,
    },
    /// The columns of an index with the same value in another column. With `one`, only the first match.
    Lookup {
        index: String,
        on: Vec<(String, Span)>,
        at: Span,
    },
    /// Fields that a policy adds: how they are called, and there.
    Enrich {
        policy: (String, Span),
        on: Option<(String, Span)>,
        with: Vec<(String, String)>,
        at: Span,
    },
    /// What SQL knows besides columns: other names for what it selects, and tables, whose names can
    /// come before those of their columns.
    Known {
        aliases: Vec<Named>,
        tables: Vec<String>,
    },
    /// What SQL selects: exactly these, even if some have the same name.
    Select(Vec<Named>),
}

#[derive(Clone, Debug)]
pub struct Query {
    pub text: String,
    pub cmds: Vec<Cmd>,
    pub sql: bool,
}

impl Query {
    pub fn text(&self, s: Span) -> &str {
        self.text.get(s.start..s.end).unwrap_or("")
    }

    /// Line and column, beginning with 1, as error messages have them.
    pub fn place(&self, s: Span) -> (usize, usize) {
        place(&self.text, s.start)
    }
}

pub fn place(text: &str, at: usize) -> (usize, usize) {
    let before = text.get(..at).unwrap_or(text);
    let line = before.matches('\n').count() + 1;
    (line, before.chars().rev().take_while(|c| *c != '\n').count() + 1)
}
