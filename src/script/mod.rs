//! Scripts: a useful part of Painless, and of the Ruby that Logstash filters use.
//!
//! Two parsers produce the same tree, which is walked for every document. A script can reach
//! nothing but what its [`Host`] hands out, runs a limited number of steps and may only build so
//! much data, so a mistake in one cannot take the server down.

pub mod event;
mod methods;
pub mod painless;
pub mod ruby;
mod statics;
pub mod times;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::Value;

use times::When;

/// Steps one run may take.
const FUEL: u64 = 5_000_000;
/// Bytes one run may allocate.
const MEMORY: usize = 64 << 20;
/// How deep functions may call each other, and brackets nest.
const DEPTH: usize = 60;
/// How many operators and calls may follow each other in one expression.
const LINKS: usize = 1000;
/// How much of the stack a script may use. Threads have twice as much.
const STACK: usize = 1 << 20;
/// How deep lists and maps may nest where all of a value is needed, which is more than JSON may.
const NEST: usize = 200;

thread_local! {
    /// The steps that comparing and printing have taken, until they are counted.
    static WORK: Cell<u64> = const { Cell::new(0) };
}

fn work(n: usize) {
    WORK.set(WORK.get().saturating_add(n as u64));
}

/// Ends the script at its next step, because what it does would never end or fit into memory.
fn give_up() {
    WORK.set(FUEL);
}

/// A list or map, which several others and variables can hold.
#[derive(Debug, Default)]
pub struct Shared<T: Parts>(Rc<RefCell<T>>);

/// Something that has values in it.
pub trait Parts {
    /// Takes out what has values in it as well.
    fn take_apart(&mut self, to: &mut Vec<V>);
}

impl Parts for Vec<V> {
    fn take_apart(&mut self, to: &mut Vec<V>) {
        to.extend(self.drain(..).filter(V::holds));
    }
}

impl Parts for Map {
    fn take_apart(&mut self, to: &mut Vec<V>) {
        to.extend(self.drain(..).map(|(_, v)| v).filter(V::holds));
    }
}

impl<T: Parts> Shared<T> {
    pub fn new(v: T) -> Shared<T> {
        Shared(Rc::new(RefCell::new(v)))
    }

    pub fn is(&self, o: &Shared<T>) -> bool {
        Rc::ptr_eq(&self.0, &o.0)
    }

    fn id(&self) -> *const () {
        Rc::as_ptr(&self.0).cast()
    }

    /// Whether others hold it too.
    fn is_shared(&self) -> bool {
        Rc::strong_count(&self.0) > 1
    }

    /// If this is the last one to hold it, nothing is left in it.
    fn empty(&mut self, to: &mut Vec<V>) {
        if let Some(c) = Rc::get_mut(&mut self.0) {
            c.get_mut().take_apart(to);
        }
    }
}

impl<T: Parts> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Shared(self.0.clone())
    }
}

impl<T: Parts> std::ops::Deref for Shared<T> {
    type Target = RefCell<T>;

    fn deref(&self) -> &RefCell<T> {
        &self.0
    }
}

/// One after the other. Lists in lists in lists would need more stack than there is if each of them dropped
/// what is in it.
impl<T: Parts> Drop for Shared<T> {
    fn drop(&mut self) {
        let mut todo = Vec::new();
        self.empty(&mut todo);
        while let Some(v) = todo.pop() {
            match v {
                V::List(mut l) => l.empty(&mut todo),
                V::Map(mut m) => m.empty(&mut todo),
                _ => {}
            }
        }
    }
}

/// Goes through all of a value. A few lists that hold each other several times can stand for more than fits
/// into any memory, so what comes again has a limit.
struct Walk {
    seen: HashSet<*const ()>,
    /// Bytes.
    left: usize,
    cut: bool,
}

impl Walk {
    fn new() -> Walk {
        Walk { seen: HashSet::new(), left: MEMORY, cut: false }
    }

    /// Whether to go on with a list or map, and whether it is inside of one that came before.
    fn enter<T: Parts>(&mut self, s: &Shared<T>, len: usize, again: bool) -> (bool, bool) {
        let again = again || s.is_shared() && !self.seen.insert(s.id());
        (!again || self.pay(32 + 32 * len), again)
    }

    fn pay(&mut self, n: usize) -> bool {
        match self.left.checked_sub(n) {
            Some(l) => self.left = l,
            None => self.cut = true,
        }
        !self.cut
    }
}

pub type Map = IndexMap<String, V>;

/// A value while a script runs.
#[derive(Clone, Debug)]
pub enum V {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    List(Shared<Vec<V>>),
    Map(Shared<Map>),
    /// `StringBuilder`.
    Buf(Rc<RefCell<String>>),
    Time(Rc<When>),
    Regex(Arc<regex::Regex>),
    /// The groups of a match; a group may be missing.
    Match(Rc<Vec<Option<String>>>, Arc<regex::Regex>),
    /// `doc['field']`.
    Field(Arc<str>, Rc<Vec<V>>),
    /// Something of the host, by kind and number.
    Obj(&'static str, u32),
    /// A class, for its functions.
    Class(Arc<str>),
}

impl From<&str> for V {
    fn from(s: &str) -> V {
        V::Str(s.into())
    }
}

impl From<String> for V {
    fn from(s: String) -> V {
        V::Str(s.into())
    }
}

impl From<&Value> for V {
    fn from(v: &Value) -> V {
        match v {
            Value::Null => V::Null,
            Value::Bool(b) => V::Bool(*b),
            Value::Number(n) => n.as_i64().map_or_else(|| V::Float(n.as_f64().unwrap_or(0.0)), V::Int),
            Value::String(s) => s.as_str().into(),
            Value::Array(a) => V::list(a.iter().map(V::from).collect()),
            Value::Object(o) => V::map(o.iter().map(|(k, v)| (k.clone(), V::from(v))).collect()),
        }
    }
}

impl V {
    pub fn list(v: Vec<V>) -> V {
        V::List(Shared::new(v))
    }

    pub fn map(m: Map) -> V {
        V::Map(Shared::new(m))
    }

    fn holds(&self) -> bool {
        matches!(self, V::List(_) | V::Map(_))
    }

    /// The JSON for a value. What is too much is left out.
    pub fn json(&self) -> Value {
        let mut w = Walk::new();
        let v = self.to_json(0, false, &mut w);
        if w.cut {
            give_up();
        }
        v
    }

    /// The JSON for a value, or a mistake if that is too much.
    pub fn whole(&self) -> Result<Value, String> {
        self.fits()?;
        Ok(self.json())
    }

    /// Makes sure that `json` can show all of it.
    fn fits(&self) -> Result<(), String> {
        fn look(v: &V, depth: usize, again: bool, w: &mut Walk) {
            w.cut |= depth > NEST;
            match v {
                _ if w.cut => {}
                V::Str(s) if s.len() > 64 && Arc::strong_count(s) > 1 => drop(w.pay(s.len())),
                V::List(l) => {
                    let v = l.borrow();
                    if let (true, again) = w.enter(l, v.len(), again) {
                        v.iter().for_each(|v| look(v, depth + 1, again, w));
                    }
                }
                V::Map(m) => {
                    let v = m.borrow();
                    if let (true, again) = w.enter(m, v.len(), again) {
                        v.values().for_each(|v| look(v, depth + 1, again, w));
                    }
                }
                _ => {}
            }
        }
        let mut w = Walk::new();
        look(self, 0, false, &mut w);
        if w.cut {
            return Err("the result of the script is too large, or nested too deeply".into());
        }
        Ok(())
    }

    fn to_json(&self, depth: usize, again: bool, w: &mut Walk) -> Value {
        if depth > NEST {
            w.cut = true;
        }
        if w.cut {
            return Value::Null;
        }
        match self {
            V::Obj(k, n) => statics::enum_name(k, *n).map_or(Value::Null, Value::from),
            V::Null | V::Class(_) => Value::Null,
            V::Bool(b) => (*b).into(),
            V::Int(i) => (*i).into(),
            V::Float(f) => (*f).into(),
            V::Str(s) => {
                // It may be in there many times.
                if s.len() > 64 && Arc::strong_count(s) > 1 && !w.pay(s.len()) {
                    return Value::Null;
                }
                (**s).into()
            }
            V::List(l) => {
                let v = l.borrow();
                work(v.len() / 8);
                match w.enter(l, v.len(), again) {
                    (true, again) => v.iter().map(|v| v.to_json(depth + 1, again, w)).collect(),
                    _ => Value::Null,
                }
            }
            V::Field(_, l) => l.iter().map(|v| v.to_json(depth + 1, again, w)).collect(),
            V::Map(m) => {
                let v = m.borrow();
                work(v.len() / 8);
                match w.enter(m, v.len(), again) {
                    (true, again) => Value::Object(
                        v.iter().map(|(k, v)| (k.clone(), v.to_json(depth + 1, again, w))).collect(),
                    ),
                    _ => Value::Null,
                }
            }
            V::Time(t) => t.json().into(),
            v => v.text().into(),
        }
    }

    /// What `toString()` and `to_s` give.
    pub fn text(&self) -> String {
        match self {
            V::Null => "null".into(),
            V::Bool(b) => b.to_string(),
            V::Int(i) => i.to_string(),
            V::Float(f) if f.is_finite() => format!("{f:?}"),
            V::Float(f) if f.is_nan() => "NaN".into(),
            V::Float(f) => if *f > 0.0 { "Infinity" } else { "-Infinity" }.into(),
            V::Str(s) => s.to_string(),
            V::Buf(s) => s.borrow().clone(),
            V::Time(t) => t.text(),
            V::Regex(r) => r.to_string(),
            V::Match(g, _) => g.first().cloned().flatten().unwrap_or_default(),
            V::Obj(k, n) => statics::enum_name(k, *n).unwrap_or_else(|| (*k).into()),
            V::Class(c) => c.to_string(),
            V::List(_) | V::Map(_) | V::Field(..) => {
                let mut out = String::new();
                self.print(&mut out, 0);
                work(out.len() / 16);
                out
            }
        }
    }

    /// Lists and maps as Java prints them.
    fn print(&self, out: &mut String, depth: usize) {
        if depth > NEST || out.len() > MEMORY {
            return give_up();
        }
        let mut list = |l: &[V]| {
            out.push('[');
            for (i, v) in l.iter().enumerate() {
                out.push_str(if i > 0 { ", " } else { "" });
                v.print(out, depth + 1);
            }
            out.push(']');
        };
        match self {
            V::List(l) => list(&l.borrow()),
            V::Field(_, l) => list(l),
            V::Map(m) => {
                out.push('{');
                for (i, (k, v)) in m.borrow().iter().enumerate() {
                    out.push_str(if i > 0 { ", " } else { "" });
                    out.push_str(k);
                    out.push('=');
                    v.print(out, depth + 1);
                }
                out.push('}');
            }
            v => out.push_str(&v.text()),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            V::Null => "null",
            V::Bool(_) => "boolean",
            V::Int(_) => "integer",
            V::Float(_) => "double",
            V::Str(_) => "string",
            V::List(_) => "list",
            V::Map(_) => "map",
            V::Buf(_) => "string builder",
            V::Time(_) => "date",
            V::Regex(_) => "pattern",
            V::Match(..) => "match",
            V::Field(..) => "doc values",
            V::Obj(k, _) => k,
            V::Class(_) => "class",
        }
    }

    /// What Java calls it.
    fn class(&self) -> &'static str {
        match self {
            V::Bool(_) => "java.lang.Boolean",
            V::Int(i) if i32::try_from(*i).is_ok() => "java.lang.Integer",
            V::Int(_) => "java.lang.Long",
            V::Float(_) => "java.lang.Double",
            V::Str(_) => "java.lang.String",
            V::List(_) => "java.util.ArrayList",
            V::Map(_) => "java.util.HashMap",
            v => v.kind(),
        }
    }

    pub fn num(&self) -> Option<f64> {
        match self {
            V::Int(i) => Some(*i as f64),
            V::Float(f) => Some(*f),
            _ => None,
        }
    }

    fn same(&self, o: &V) -> bool {
        if !self.holds() {
            return self.same_in(o, 0, &mut 0);
        }
        let mut steps = 0;
        let same = self.same_in(o, 0, &mut steps);
        work(steps / 4);
        same
    }

    /// Whether comparing lists or maps has to end.
    fn too_much(depth: usize, steps: &mut usize) -> bool {
        *steps += 1;
        let end = depth > NEST || *steps > FUEL as usize;
        if end {
            give_up();
        }
        end
    }

    fn same_in(&self, o: &V, depth: usize, steps: &mut usize) -> bool {
        match (self, o) {
            (V::Null, V::Null) => true,
            (V::Bool(a), V::Bool(b)) => a == b,
            (V::Int(a), V::Int(b)) => a == b,
            (V::Str(a), V::Str(b)) => a == b,
            (V::Time(a), V::Time(b)) => a.at == b.at,
            (V::Regex(a), V::Regex(b)) => a.as_str() == b.as_str(),
            (V::Class(a), V::Class(b)) => a == b,
            (V::Obj(a, i), V::Obj(b, j)) => a == b && i == j,
            (V::List(a), V::List(b)) if a.is(b) => true,
            (V::Map(a), V::Map(b)) if a.is(b) => true,
            (V::List(_), V::List(_)) | (V::Map(_), V::Map(_)) if V::too_much(depth, steps) => false,
            (V::List(a), V::List(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| a.same_in(b, depth + 1, steps))
            }
            (V::Map(a), V::Map(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                let mut same =
                    |(k, v): (&String, &V)| b.get(k).is_some_and(|w| v.same_in(w, depth + 1, steps));
                a.len() == b.len() && a.iter().all(&mut same)
            }
            (V::Buf(a), b) => matches!(b, V::Buf(b) if Rc::ptr_eq(a, b)),
            _ => match (self.num(), o.num()) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            },
        }
    }

    fn order(&self, o: &V) -> Option<std::cmp::Ordering> {
        if !self.holds() {
            return self.order_in(o, 0, &mut 0);
        }
        let mut steps = 0;
        let order = self.order_in(o, 0, &mut steps);
        work(steps / 4);
        order
    }

    fn order_in(&self, o: &V, depth: usize, steps: &mut usize) -> Option<std::cmp::Ordering> {
        match (self, o) {
            (V::Int(a), V::Int(b)) => Some(a.cmp(b)),
            (V::Str(a), V::Str(b)) => Some(a.cmp(b)),
            (V::Bool(a), V::Bool(b)) => Some(a.cmp(b)),
            (V::Time(a), V::Time(b)) => Some(a.at.cmp(&b.at)),
            (V::List(_), V::List(_)) if V::too_much(depth, steps) => None,
            (V::List(a), V::List(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                for (x, y) in a.iter().zip(b.iter()) {
                    let o = x.order_in(y, depth + 1, steps)?;
                    if o.is_ne() {
                        return Some(o);
                    }
                }
                Some(a.len().cmp(&b.len()))
            }
            _ => self.num()?.partial_cmp(&o.num()?),
        }
    }
}

/// What surrounds a script.
pub trait Host {
    /// The value behind a name such as `params`, `ctx` or `_score`.
    fn global(&self, name: &str) -> Option<V>;

    /// Calls `name` on something of the host, or a function of its own when `obj` is empty.
    fn call(&self, obj: &str, id: u32, name: &str, args: &[V]) -> Result<V, String> {
        let _ = (id, args);
        Err(format!("{obj}.{name} is not available here"))
    }

    /// Changes a variable that outlives the script (`@name` in Ruby).
    fn assign(&self, name: &str, _: V) -> Result<(), String> {
        Err(format!("cannot assign to {name}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Cmp,
    /// Finds a pattern in a text.
    Find,
    NotFind,
    /// The pattern has to match all of the text.
    Match,
    /// `===` of Ruby, with the pattern on the left.
    Case,
}

#[derive(Debug, Clone)]
pub enum Lit {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    Regex(Arc<regex::Regex>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ty {
    Int,
    Long,
    Float,
    Bool,
    Str,
    List,
    Map,
    Number,
    Time,
    Null,
    Any,
}

#[derive(Debug, Clone)]
pub struct Block {
    pub params: Vec<usize>,
    pub body: Vec<St>,
}

#[derive(Debug, Clone)]
pub enum Ex {
    Lit(Lit),
    Var(usize),
    Global(Arc<str>),
    Class(Arc<str>),
    List(Vec<Ex>),
    Map(Vec<(Ex, Ex)>),
    /// `a..b`, `a...b` without the end.
    Range(Box<(Ex, Ex)>, bool),
    /// Text with values in it.
    Text(Vec<Ex>),
    Not(Box<Ex>),
    Neg(Box<Ex>),
    BitNot(Box<Ex>),
    Bin(Op, Box<(Ex, Ex)>),
    And(Box<(Ex, Ex)>),
    Or(Box<(Ex, Ex)>),
    Cond(Box<(Ex, Ex, Ex)>),
    /// The second one if the first is null.
    Elvis(Box<(Ex, Ex)>),
    /// The flag is for `?.` and `&.`: null stays null.
    Index(Box<(Ex, Ex)>, bool),
    Prop(Box<Ex>, Arc<str>, bool),
    Call(Box<Ex>, Arc<str>, Vec<Ex>, Option<Box<Block>>, bool),
    /// A function of the script.
    Own(usize, Vec<Ex>),
    /// A function of the host.
    Host(Arc<str>, Vec<Ex>),
    Set(Box<(Ex, Ex)>, Option<Op>),
    /// `||=`
    SetIfNot(Box<(Ex, Ex)>),
    /// `a, b = ...`
    Spread(Vec<Ex>, Box<Ex>),
    /// Adds a number; the flag asks for the value from before.
    Step(Box<Ex>, i64, bool),
    Cast(Ty, Box<Ex>),
    Is(Box<Ex>, Ty),
    Group(usize),
    Do(Vec<St>),
}

#[derive(Debug, Clone)]
pub enum St {
    Ex(Ex),
    Let(usize, Option<Ty>, Option<Ex>),
    If(Ex, Vec<St>, Vec<St>),
    /// The body runs once before the first check if the flag is set.
    While(Ex, Vec<St>, bool),
    For(Vec<St>, Option<Ex>, Vec<Ex>, Vec<St>),
    Each(Vec<usize>, Ex, Vec<St>),
    Return(Option<Ex>),
    Break,
    /// `continue`, and `next` with the value of a block.
    Next(Option<Ex>),
    Throw(Ex),
    Try(Vec<St>, Option<usize>, Vec<St>, Vec<St>),
    /// `case x when a, b then ...`
    Case(Option<Ex>, Vec<(Vec<Ex>, Vec<St>)>, Vec<St>),
}

#[derive(Debug, Clone)]
pub struct Func {
    pub params: usize,
    pub slots: usize,
    pub body: Vec<St>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Lang {
    Painless,
    Ruby,
}

/// A script that was understood.
#[derive(Debug, Clone)]
pub struct Script {
    pub lang: Lang,
    pub body: Vec<St>,
    pub slots: usize,
    pub funcs: Vec<Func>,
}

/// Why execution left a block.
enum Stop {
    Error(String),
    Break,
    Next(V),
    Return(V),
}

impl From<String> for Stop {
    fn from(s: String) -> Stop {
        Stop::Error(s)
    }
}

impl From<&str> for Stop {
    fn from(s: &str) -> Stop {
        Stop::Error(s.into())
    }
}

type Res<T = V> = Result<T, Stop>;

struct Run<'a> {
    s: &'a Script,
    host: &'a dyn Host,
    vars: Vec<V>,
    /// Where the variables of the current function start.
    base: usize,
    depth: usize,
    fuel: u64,
    memory: usize,
    /// Where the stack was when this began.
    stack: usize,
    /// `$1` and so on.
    groups: Vec<Option<String>>,
}

/// About where the stack is now.
#[inline(always)]
fn here() -> usize {
    let x = 0u8;
    std::ptr::from_ref(std::hint::black_box(&x)) as usize
}

impl Script {
    /// Runs the script. The value is the one returned, or that of the last statement.
    pub fn run(&self, host: &dyn Host) -> Result<V, String> {
        WORK.set(0);
        let mut r = Run {
            s: self,
            host,
            vars: vec![V::Null; self.slots],
            base: 0,
            depth: 0,
            fuel: FUEL,
            memory: MEMORY,
            stack: here(),
            groups: vec![],
        };
        let v = r.block(&self.body);
        // What the last statement did counts as well.
        if v.is_ok() || matches!(v, Err(Stop::Return(_) | Stop::Next(_))) {
            if let Err(Stop::Error(e)) = r.tick() {
                return Err(e);
            }
        }
        match v {
            // Whoever wants to know the result can have all of it.
            Ok(v) | Err(Stop::Return(v) | Stop::Next(v)) if v.holds() => v.fits().map(|()| v),
            Ok(v) | Err(Stop::Return(v) | Stop::Next(v)) => Ok(v),
            Err(Stop::Break) => Ok(V::Null),
            Err(Stop::Error(e)) => Err(e),
        }
    }
}

fn index_of(i: i64, len: usize) -> Option<usize> {
    let i = if i < 0 { i + len as i64 } else { i };
    usize::try_from(i).ok().filter(|i| *i < len)
}

/// The key a value stands for in a map: all keys are text here.
fn key(v: &V) -> String {
    match v {
        V::Str(s) => s.to_string(),
        v => v.text(),
    }
}

impl Run<'_> {
    fn ruby(&self) -> bool {
        self.s.lang == Lang::Ruby
    }

    fn tick(&mut self) -> Res<()> {
        let more = WORK.take();
        if self.fuel <= more {
            self.fuel = 0;
            return Err("the script runs for too long".into());
        }
        self.fuel -= 1 + more;
        // A stack that is full ends the whole server.
        if self.stack.abs_diff(here()) > STACK {
            return Err("the script is nested too deeply".into());
        }
        Ok(())
    }

    /// Makes sure that nothing comes to be inside itself, because it would never be freed.
    fn apart<'v>(&mut self, own: *const (), new: impl IntoIterator<Item = &'v V>) -> Res<()> {
        let mut todo: Vec<V> = new.into_iter().filter(|v| v.holds()).cloned().collect();
        let mut seen = HashSet::new();
        while let Some(v) = todo.pop() {
            self.tick()?;
            let id = match &v {
                V::List(l) => l.id(),
                V::Map(m) => m.id(),
                _ => continue,
            };
            if id == own {
                return Err("a list or map cannot be put into itself".into());
            }
            if !seen.insert(id) {
                continue;
            }
            match &v {
                V::List(l) => {
                    work(l.borrow().len() / 8);
                    todo.extend(l.borrow().iter().filter(|v| v.holds()).cloned());
                }
                V::Map(m) => {
                    work(m.borrow().len() / 8);
                    todo.extend(m.borrow().values().filter(|v| v.holds()).cloned());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn grow(&mut self, n: usize) -> Res<()> {
        match self.memory.checked_sub(n) {
            Some(m) => {
                self.memory = m;
                Ok(())
            }
            None => Err("the script uses too much memory".into()),
        }
    }

    fn str(&mut self, s: impl Into<String>) -> Res {
        let s = s.into();
        self.grow(s.len() + 24)?;
        Ok(V::Str(s.into()))
    }

    fn list(&mut self, l: Vec<V>) -> Res {
        self.grow(l.len() * 24 + 48)?;
        Ok(V::list(l))
    }

    fn truthy(&self, v: &V) -> Res<bool> {
        match v {
            V::Bool(b) => Ok(*b),
            V::Null if self.ruby() => Ok(false),
            _ if self.ruby() => Ok(true),
            v => Err(format!("cannot use {} as a condition", v.kind()).into()),
        }
    }

    fn block(&mut self, b: &[St]) -> Res {
        let mut last = V::Null;
        for s in b {
            last = self.exec(s)?;
        }
        Ok(last)
    }

    /// Runs the body of a loop. `false` ends it.
    fn turn(&mut self, b: &[St]) -> Res<bool> {
        match self.block(b) {
            Ok(_) | Err(Stop::Next(_)) => Ok(true),
            Err(Stop::Break) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn check(&mut self, c: &Ex) -> Res<bool> {
        let v = self.eval(c)?;
        self.truthy(&v)
    }

    fn exec(&mut self, s: &St) -> Res {
        self.tick()?;
        match s {
            St::Ex(e) => return self.eval(e),
            St::Let(slot, ty, e) => {
                let mut v = match e {
                    Some(e) => self.eval(e)?,
                    None => match ty {
                        Some(Ty::Int | Ty::Long) => V::Int(0),
                        Some(Ty::Float) => V::Float(0.0),
                        Some(Ty::Bool) => V::Bool(false),
                        _ => V::Null,
                    },
                };
                if let (Some(t @ (Ty::Int | Ty::Long | Ty::Float)), Some(_)) = (ty, v.num()) {
                    v = self.cast(*t, v)?;
                }
                self.vars[self.base + slot] = v;
            }
            St::If(c, a, b) => {
                let b = if self.check(c)? { a } else { b };
                return self.block(b);
            }
            St::While(c, b, first) => {
                let mut go = *first || self.check(c)?;
                while go {
                    self.tick()?;
                    go = self.turn(b)? && self.check(c)?;
                }
            }
            St::For(init, c, step, b) => {
                self.block(init)?;
                loop {
                    self.tick()?;
                    if let Some(c) = c {
                        if !self.check(c)? {
                            break;
                        }
                    }
                    if !self.turn(b)? {
                        break;
                    }
                    for e in step {
                        self.eval(e)?;
                    }
                }
            }
            St::Each(slots, e, b) => {
                let v = self.eval(e)?;
                for x in self.items(&v)? {
                    self.tick()?;
                    self.bind(slots, vec![x]);
                    if !self.turn(b)? {
                        break;
                    }
                }
            }
            St::Return(e) => {
                let v = e.as_ref().map_or(Ok(V::Null), |e| self.eval(e))?;
                return Err(Stop::Return(v));
            }
            St::Break => return Err(Stop::Break),
            St::Next(e) => {
                let v = e.as_ref().map_or(Ok(V::Null), |e| self.eval(e))?;
                return Err(Stop::Next(v));
            }
            St::Throw(e) => {
                let v = self.eval(e)?;
                return Err(Stop::Error(match &v {
                    V::Map(m) if m.borrow().contains_key("message") => m.borrow()["message"].text(),
                    v => v.text(),
                }));
            }
            St::Try(body, slot, handler, finally) => {
                let (base, depth, vars) = (self.base, self.depth, self.vars.len());
                let r = match self.block(body) {
                    // Limits are not for the script to ignore.
                    Err(Stop::Error(m)) if self.fuel > 0 => {
                        (self.base, self.depth) = (base, depth);
                        self.vars.truncate(vars);
                        if let Some(s) = slot {
                            let m = V::map([("message".to_string(), V::from(m))].into_iter().collect());
                            self.vars[base + s] = m;
                        }
                        self.block(handler)
                    }
                    r => r,
                };
                self.block(finally)?;
                return r;
            }
            St::Case(e, arms, other) => {
                let v = e.as_ref().map(|e| self.eval(e)).transpose()?;
                for (tests, body) in arms {
                    for t in tests {
                        let t = self.eval(t)?;
                        let hit = match &v {
                            Some(v) => {
                                let r = self.bin(Op::Case, t, v.clone())?;
                                self.truthy(&r)?
                            }
                            None => self.truthy(&t)?,
                        };
                        if hit {
                            return self.block(body);
                        }
                    }
                }
                return self.block(other);
            }
        }
        Ok(V::Null)
    }

    /// Gives the parameters of a block their values, taking a pair apart if there are more
    /// parameters than values.
    fn bind(&mut self, slots: &[usize], mut args: Vec<V>) {
        if slots.len() > 1 && args.len() == 1 {
            if let V::List(l) = &args[0] {
                let l = l.borrow().clone();
                args = l;
            }
        }
        let mut it = args.into_iter();
        for s in slots {
            self.vars[self.base + s] = it.next().unwrap_or(V::Null);
        }
    }

    /// Calls a block.
    fn yields(&mut self, b: &Block, args: Vec<V>) -> Res {
        self.tick()?;
        self.bind(&b.params, args);
        match self.block(&b.body) {
            Err(Stop::Next(v)) => Ok(v),
            // `return` in a lambda of Painless ends the lambda, in Ruby everything.
            Err(Stop::Return(v)) if !self.ruby() => Ok(v),
            r => r,
        }
    }

    fn items(&mut self, v: &V) -> Res<Vec<V>> {
        Ok(match v {
            V::List(l) => l.borrow().clone(),
            V::Field(_, l) => l.to_vec(),
            V::Map(m) if self.ruby() => {
                let m = m.borrow().clone();
                self.grow(m.len() * 100)?;
                m.into_iter().map(|(k, v)| V::list(vec![k.into(), v])).collect()
            }
            V::Map(m) => m.borrow().keys().map(|k| V::from(k.as_str())).collect(),
            v => return Err(format!("cannot go through {}", v.kind()).into()),
        })
    }

    fn eval(&mut self, e: &Ex) -> Res {
        self.tick()?;
        Ok(match e {
            Ex::Lit(l) => match l {
                Lit::Null => V::Null,
                Lit::Bool(b) => V::Bool(*b),
                Lit::Int(i) => V::Int(*i),
                Lit::Float(f) => V::Float(*f),
                Lit::Str(s) => V::Str(s.clone()),
                Lit::Regex(r) => V::Regex(r.clone()),
            },
            Ex::Var(i) => self.vars[self.base + i].clone(),
            Ex::Global(n) => match self.host.global(n) {
                Some(v) => v,
                None if n.starts_with('@') => V::Null,
                None => return Err(format!("[{n}] is not available here").into()),
            },
            Ex::Class(c) => V::Class(c.clone()),
            Ex::List(l) => {
                let l = l.iter().map(|e| self.eval(e)).collect::<Res<Vec<_>>>()?;
                self.list(l)?
            }
            Ex::Map(l) => {
                let mut m = Map::with_capacity(l.len());
                for (k, v) in l {
                    let k = self.eval(k)?;
                    m.insert(key(&k), self.eval(v)?);
                }
                self.grow(m.len() * 80 + 64)?;
                V::map(m)
            }
            Ex::Range(r, open) => {
                let (a, b) = (self.eval(&r.0)?, self.eval(&r.1)?);
                let (V::Int(a), V::Int(b)) = (&a, &b) else { return Err("ranges need integers".into()) };
                let b = if *open { *b } else { b + 1 };
                self.grow((b - a).max(0) as usize * 24)?;
                V::list((*a..b).map(V::Int).collect())
            }
            Ex::Text(parts) => {
                let mut out = String::new();
                for p in parts {
                    match self.eval(p)? {
                        V::Null => {}
                        v => out.push_str(&v.text()),
                    }
                }
                self.str(out)?
            }
            Ex::Not(e) => V::Bool(!self.check(e)?),
            Ex::Neg(e) => match self.eval(e)? {
                V::Int(i) => V::Int(i.wrapping_neg()),
                V::Float(f) => V::Float(-f),
                v => return Err(format!("cannot negate {}", v.kind()).into()),
            },
            Ex::BitNot(e) => match self.eval(e)? {
                V::Int(i) => V::Int(!i),
                v => return Err(format!("cannot apply ~ to {}", v.kind()).into()),
            },
            Ex::Bin(op, ab) => {
                let (a, b) = (self.eval(&ab.0)?, self.eval(&ab.1)?);
                self.bin(*op, a, b)?
            }
            Ex::And(ab) => {
                let a = self.eval(&ab.0)?;
                if !self.truthy(&a)? {
                    return Ok(a);
                }
                let b = self.eval(&ab.1)?;
                if !self.ruby() {
                    self.truthy(&b)?;
                }
                b
            }
            Ex::Or(ab) => {
                let a = self.eval(&ab.0)?;
                if self.truthy(&a)? {
                    return Ok(a);
                }
                let b = self.eval(&ab.1)?;
                if !self.ruby() {
                    self.truthy(&b)?;
                }
                b
            }
            Ex::Cond(c) => {
                let b = if self.check(&c.0)? { &c.1 } else { &c.2 };
                self.eval(b)?
            }
            Ex::Elvis(ab) => match self.eval(&ab.0)? {
                V::Null => self.eval(&ab.1)?,
                v => v,
            },
            Ex::Index(ab, safe) => {
                let a = self.eval(&ab.0)?;
                if *safe && matches!(a, V::Null) {
                    return Ok(V::Null);
                }
                let i = self.eval(&ab.1)?;
                self.index(&a, i)?
            }
            Ex::Prop(a, name, safe) => {
                let a = self.eval(a)?;
                if *safe && matches!(a, V::Null) {
                    return Ok(V::Null);
                }
                self.prop(a, name)?
            }
            Ex::Call(a, name, args, b, safe) => {
                let r = self.eval(a)?;
                if *safe && matches!(r, V::Null) {
                    return Ok(V::Null);
                }
                let args = args.iter().map(|e| self.eval(e)).collect::<Res<Vec<_>>>()?;
                // Text cannot be changed in place, so what would do that sets the variable.
                if self.ruby() {
                    let change = name.strip_suffix('!').or((&**name == "concat").then_some("concat"));
                    if let Some(n) = change {
                        let v = self.method(r.clone(), n, args, b.as_deref())?;
                        let same = v.same(&r);
                        match (&r, &v) {
                            (V::List(old), V::List(new)) if !old.is(new) => {
                                let new = new.borrow().clone();
                                self.apart(old.id(), &new)?;
                                *old.borrow_mut() = new;
                            }
                            (V::Map(old), V::Map(new)) if !old.is(new) => {
                                let new = new.borrow().clone();
                                self.apart(old.id(), new.values())?;
                                *old.borrow_mut() = new;
                            }
                            (V::Str(_), _) if matches!(**a, Ex::Var(_) | Ex::Index(..) | Ex::Global(_)) => {
                                self.set(a, v.clone())?;
                            }
                            _ => {}
                        }
                        return Ok(if same && n != "concat" { V::Null } else { v });
                    }
                }
                self.method(r, name, args, b.as_deref())?
            }
            Ex::Own(i, args) => {
                let args = args.iter().map(|e| self.eval(e)).collect::<Res<Vec<_>>>()?;
                let f = &self.s.funcs[*i];
                if self.depth >= DEPTH {
                    return Err("functions call each other too deeply".into());
                }
                let (base, len) = (self.base, self.vars.len());
                self.vars.extend(args);
                self.vars.resize(len + f.slots, V::Null);
                (self.base, self.depth) = (len, self.depth + 1);
                let r = self.block(&f.body);
                (self.base, self.depth) = (base, self.depth - 1);
                self.vars.truncate(len);
                match r {
                    Ok(v) | Err(Stop::Return(v)) => v,
                    Err(e) => return Err(e),
                }
            }
            Ex::Host(name, args) => {
                let args = args.iter().map(|e| self.eval(e)).collect::<Res<Vec<_>>>()?;
                self.host.call("", 0, name, &args)?
            }
            Ex::Set(ab, op) => {
                let v = match op {
                    None => self.eval(&ab.1)?,
                    Some(op) => {
                        let old = self.eval(&ab.0)?;
                        let new = self.eval(&ab.1)?;
                        self.bin(*op, old, new)?
                    }
                };
                self.set(&ab.0, v.clone())?;
                v
            }
            Ex::SetIfNot(ab) => {
                let old = self.eval(&ab.0)?;
                if self.truthy(&old)? {
                    return Ok(old);
                }
                let v = self.eval(&ab.1)?;
                self.set(&ab.0, v.clone())?;
                v
            }
            Ex::Spread(to, from) => {
                let v = self.eval(from)?;
                let l = match &v {
                    V::List(l) => l.borrow().clone(),
                    v => vec![v.clone()],
                };
                for (i, t) in to.iter().enumerate() {
                    self.set(t, l.get(i).cloned().unwrap_or(V::Null))?;
                }
                v
            }
            Ex::Step(e, n, post) => {
                let old = self.eval(e)?;
                let new = self.bin(Op::Add, old.clone(), V::Int(*n))?;
                self.set(e, new.clone())?;
                if *post {
                    old
                } else {
                    new
                }
            }
            Ex::Cast(t, e) => {
                let v = self.eval(e)?;
                self.cast(*t, v)?
            }
            Ex::Is(e, t) => {
                let v = self.eval(e)?;
                V::Bool(match t {
                    Ty::Int => matches!(v, V::Int(i) if i32::try_from(i).is_ok()),
                    Ty::Long => matches!(v, V::Int(_)),
                    Ty::Float => matches!(v, V::Float(_)),
                    Ty::Number => v.num().is_some(),
                    Ty::Bool => matches!(v, V::Bool(_)),
                    Ty::Str => matches!(v, V::Str(_)),
                    Ty::List => matches!(v, V::List(_)),
                    Ty::Map => matches!(v, V::Map(_)),
                    Ty::Time => matches!(v, V::Time(_)),
                    Ty::Null => matches!(v, V::Null),
                    Ty::Any => true,
                })
            }
            Ex::Group(i) => self.groups.get(*i).cloned().flatten().map_or(V::Null, V::from),
            Ex::Do(b) => self.block(b)?,
        })
    }

    fn cast(&mut self, t: Ty, v: V) -> Res {
        Ok(match (t, &v) {
            (Ty::Int, V::Int(i)) => V::Int(i64::from(*i as i32)),
            (Ty::Int, V::Float(f)) => V::Int(i64::from(*f as i32)),
            (Ty::Long, V::Float(f)) => V::Int(*f as i64),
            (Ty::Float, V::Int(i)) => V::Float(*i as f64),
            (Ty::Str, V::Null) => V::Null,
            (Ty::Str, V::Str(_)) => v,
            (Ty::Int | Ty::Long | Ty::Float, V::Str(_) | V::Null | V::Map(_) | V::List(_)) => {
                return Err(format!("cannot cast {} to a number", v.kind()).into())
            }
            _ => v,
        })
    }

    fn set(&mut self, to: &Ex, v: V) -> Res<()> {
        match to {
            Ex::Var(i) => self.vars[self.base + i] = v,
            Ex::Global(n) => self.host.assign(n, v)?,
            Ex::Index(ab, _) => {
                let (a, i) = (self.eval(&ab.0)?, self.eval(&ab.1)?);
                self.put(&a, &i, v)?;
            }
            Ex::Prop(a, n, _) => {
                let a = self.eval(a)?;
                match &a {
                    V::Map(_) => self.put(&a, &V::from(&**n), v)?,
                    // Only conditions of pipelines have it so.
                    V::Obj("ctx", _) => {
                        return Err("Mutating ingest documents in conditionals is not supported".into());
                    }
                    a => return Err(format!("cannot set [{n}] of {}", a.kind()).into()),
                }
            }
            // `event.timestamp = ...`
            Ex::Call(a, n, args, None, _) if args.is_empty() => {
                let a = self.eval(a)?;
                match &a {
                    V::Obj(k, id) => {
                        self.host.call(k, *id, &format!("{n}="), &[v])?;
                    }
                    a => return Err(format!("cannot set {n} of {}", a.kind()).into()),
                }
            }
            _ => return Err("cannot assign to this".into()),
        }
        Ok(())
    }

    fn put(&mut self, a: &V, i: &V, v: V) -> Res<()> {
        self.grow(80)?;
        match (a, i) {
            (V::Map(m), i) => {
                self.apart(m.id(), [&v])?;
                m.borrow_mut().insert(key(i), v);
            }
            (V::List(l), V::Int(i)) => {
                self.apart(l.id(), [&v])?;
                let mut l = l.borrow_mut();
                let n = l.len();
                match index_of(*i, n) {
                    Some(i) => l[i] = v,
                    None if self.s.lang == Lang::Ruby && *i >= 0 && *i < 1 << 20 => {
                        l.resize(*i as usize, V::Null);
                        l.push(v);
                    }
                    None => return Err(format!("index {i} out of bounds for length {n}").into()),
                }
            }
            (V::Obj(k, id), i) => {
                self.host.call(k, *id, "[]=", &[i.clone(), v])?;
            }
            (a, _) => return Err(format!("cannot set an element of {}", a.kind()).into()),
        }
        Ok(())
    }

    fn index(&mut self, a: &V, i: V) -> Res {
        Ok(match (a, &i) {
            (V::Map(m), i) => m.borrow().get(&key(i)).cloned().unwrap_or(V::Null),
            (V::List(l), V::Int(i)) => {
                let l = l.borrow();
                match index_of(*i, l.len()) {
                    Some(i) => l[i].clone(),
                    None if self.ruby() => V::Null,
                    None => return Err(format!("index {i} out of bounds for length {}", l.len()).into()),
                }
            }
            (V::Field(_, l), V::Int(i)) => match index_of(*i, l.len()) {
                Some(i) => l[i].clone(),
                None => return Err(format!("index {i} out of bounds for length {}", l.len()).into()),
            },
            // `list[1..3]`
            (V::List(l), V::List(r)) => {
                let (l, r) = (l.borrow(), r.borrow());
                let ends = r.first().zip(r.last());
                let Some((V::Int(a), V::Int(_))) = ends else { return Ok(V::list(vec![])) };
                let from = index_of(*a, l.len()).unwrap_or(l.len());
                V::list(l[from..].iter().take(r.len()).cloned().collect())
            }
            (V::Match(g, _), V::Int(i)) => {
                usize::try_from(*i).ok().and_then(|i| g.get(i).cloned().flatten()).map_or(V::Null, V::from)
            }
            (V::Match(g, r), V::Str(n)) => {
                let i = r.capture_names().position(|c| c == Some(&**n));
                i.and_then(|i| g.get(i).cloned().flatten()).map_or(V::Null, V::from)
            }
            (V::Str(s), V::Int(i)) => {
                let n = if s.is_ascii() { s.len() } else { s.chars().count() };
                index_of(*i, n).and_then(|i| s.chars().nth(i)).map_or(V::Null, |c| c.to_string().into())
            }
            (V::Str(_), _) => return self.method(a.clone(), "slice", vec![i], None),
            (V::Obj(k, id), i) => self.host.call(k, *id, "[]", std::slice::from_ref(i))?,
            (V::Null, _) => return Err("cannot take an element of null".into()),
            (a, i) => return Err(format!("cannot take element {} of {}", i.text(), a.kind()).into()),
        })
    }

    /// `a.name` in Painless: a key of a map, or short for `a.getName()`.
    fn prop(&mut self, a: V, name: &str) -> Res {
        match &a {
            V::Map(m) => return Ok(m.borrow().get(name).cloned().unwrap_or(V::Null)),
            V::List(l) if name == "length" => return Ok(V::Int(l.borrow().len() as i64)),
            V::Field(_, l) if name == "length" => return Ok(V::Int(l.len() as i64)),
            V::Null => {
                return Err(format!("cannot access method/field [{name}] from a null def reference").into());
            }
            V::Obj(k, id) => {
                return Ok(match statics::enum_method(k, *id, name, &[])? {
                    Some(v) => v,
                    None => self.host.call(k, *id, "[]", &[name.into()])?,
                })
            }
            _ => {}
        }
        let class = a.class();
        self.method(a, name, vec![], None).map_err(|e| match e {
            // It says how a method was called, but this looks like a field.
            Stop::Error(m) if m == format!("dynamic method [{class}, {name}/0] not found") => {
                format!("dynamic getter [{class}, {name}] not found").into()
            }
            e => e,
        })
    }

    fn bin(&mut self, op: Op, a: V, b: V) -> Res {
        use Op::*;
        match op {
            Eq => return Ok(V::Bool(a.same(&b))),
            Ne => return Ok(V::Bool(!a.same(&b))),
            Lt | Le | Gt | Ge => {
                let Some(o) = a.order(&b) else {
                    if a.num().is_some() && b.num().is_some() {
                        return Ok(V::Bool(false)); // NaN
                    }
                    return Err(format!("cannot compare {} with {}", a.kind(), b.kind()).into());
                };
                return Ok(V::Bool(match op {
                    Lt => o.is_lt(),
                    Le => o.is_le(),
                    Gt => o.is_gt(),
                    _ => o.is_ge(),
                }));
            }
            Cmp => return Ok(a.order(&b).map_or(V::Null, |o| V::Int(o as i64))),
            Find | NotFind | Match => return self.find(op, a, b),
            Case => {
                return Ok(V::Bool(match (&a, &b) {
                    (V::Regex(_), V::Str(_)) => {
                        let r = self.find(Find, a, b)?;
                        self.truthy(&r)?
                    }
                    (V::Regex(_), _) => false,
                    (V::Class(c), v) => statics::is_a(v, c),
                    (V::List(l), v) if !matches!(v, V::List(_)) => l.borrow().iter().any(|x| x.same(v)),
                    _ => a.same(&b),
                }))
            }
            _ => {}
        }
        Ok(match (op, &a, &b) {
            (Add, V::Int(a), V::Int(b)) => V::Int(a.wrapping_add(*b)),
            (Sub, V::Int(a), V::Int(b)) => V::Int(a.wrapping_sub(*b)),
            (Mul, V::Int(a), V::Int(b)) => V::Int(a.wrapping_mul(*b)),
            (Div | Mod, V::Int(_), V::Int(0)) => return Err("/ by zero".into()),
            (Div, V::Int(a), V::Int(b)) if self.ruby() => {
                let q = a.wrapping_div(*b);
                V::Int(if a.wrapping_rem(*b) != 0 && (*a < 0) != (*b < 0) { q - 1 } else { q })
            }
            (Div, V::Int(a), V::Int(b)) => V::Int(a.wrapping_div(*b)),
            (Mod, V::Int(a), V::Int(b)) if self.ruby() => {
                let r = a.wrapping_rem(*b);
                V::Int(if r != 0 && (r < 0) != (*b < 0) { r + b } else { r })
            }
            (Mod, V::Int(a), V::Int(b)) => V::Int(a.wrapping_rem(*b)),
            (Pow, V::Int(a), V::Int(b)) if *b >= 0 => {
                V::Int(a.checked_pow(u32::try_from(*b).unwrap_or(u32::MAX)).ok_or("number too large")?)
            }
            (BitAnd, V::Int(a), V::Int(b)) => V::Int(a & b),
            (BitOr, V::Int(a), V::Int(b)) => V::Int(a | b),
            (BitXor, V::Int(a), V::Int(b)) => V::Int(a ^ b),
            (Shl, V::Int(a), V::Int(b)) => V::Int(a.wrapping_shl(*b as u32)),
            (Shr, V::Int(a), V::Int(b)) => V::Int(a.wrapping_shr(*b as u32)),
            (UShr, V::Int(a), V::Int(b)) => V::Int((*a as u64).wrapping_shr(*b as u32) as i64),
            (BitAnd, V::Bool(a), V::Bool(b)) => V::Bool(a & b),
            (BitOr, V::Bool(a), V::Bool(b)) => V::Bool(a | b),
            (BitXor, V::Bool(a), V::Bool(b)) => V::Bool(a ^ b),
            (Sub, V::Time(a), V::Time(b)) => V::Float((a.at.ms - b.at.ms) as f64 / 1000.0),
            (Add | Sub, V::Time(t), b) if self.ruby() && b.num().is_some() => {
                let ms = (b.num().unwrap_or(0.0) * 1000.0).round() as i64;
                When::stamp(if op == Add { t.at.ms + ms } else { t.at.ms - ms }, t.zone).into()
            }
            (Add, V::List(a), V::List(b)) => {
                let l = [&a.borrow()[..], &b.borrow()[..]].concat();
                self.list(l)?
            }
            (Sub, V::List(a), V::List(b)) => {
                let b = b.borrow();
                V::list(a.borrow().iter().filter(|x| !b.iter().any(|y| y.same(x))).cloned().collect())
            }
            (BitAnd, V::List(a), V::List(b)) => {
                let b = b.borrow();
                V::list(a.borrow().iter().filter(|x| b.iter().any(|y| y.same(x))).cloned().collect())
            }
            (BitOr, V::List(_), V::List(_)) => {
                let l = self.bin(Add, a, b)?;
                self.method(l, "uniq", vec![], None)?
            }
            (Shl, V::List(l), _) => {
                self.grow(24)?;
                self.apart(l.id(), [&b])?;
                l.borrow_mut().push(b);
                a
            }
            (Shl, V::Str(a), V::Str(b)) if self.ruby() => self.str(format!("{a}{b}"))?,
            (Mul, V::Str(s), V::Int(n)) if self.ruby() => {
                let n = usize::try_from(*n).map_err(|_| "negative argument".to_string())?;
                self.grow(s.len().saturating_mul(n))?;
                s.repeat(n).into()
            }
            (Mod, V::Str(s), v) if self.ruby() => {
                let args = match v {
                    V::List(l) => l.borrow().clone(),
                    v => vec![v.clone()],
                };
                let s = statics::format(s, &args)?;
                self.str(s)?
            }
            (Add, V::Str(a), V::Str(b)) => {
                let mut s = String::with_capacity(a.len() + b.len());
                s.push_str(a);
                s.push_str(b);
                self.str(s)?
            }
            (Add, V::Str(_) | V::Buf(_), _) | (Add, _, V::Str(_) | V::Buf(_)) if !self.ruby() => {
                self.str(a.text() + &b.text())?
            }
            _ => match (a.num(), b.num()) {
                (Some(a), Some(b)) => V::Float(match op {
                    Add => a + b,
                    Sub => a - b,
                    Mul => a * b,
                    Div => a / b,
                    Mod if self.ruby() => a - b * (a / b).floor(),
                    Mod => a % b,
                    Pow => a.powf(b),
                    _ => return Err("this operator needs integers".into()),
                }),
                _ => {
                    return Err(format!("cannot combine {} and {} with {op:?}", a.kind(), b.kind()).into());
                }
            },
        })
    }

    /// `=~` and its relatives. In Ruby the result is a position, and `$1` gets set.
    fn find(&mut self, op: Op, a: V, b: V) -> Res {
        let (r, s) = match (&a, &b) {
            (V::Regex(r), s) | (s, V::Regex(r)) => (r.clone(), s.clone()),
            _ => return Err("a pattern is needed here".into()),
        };
        let s = match &s {
            V::Null if self.ruby() => return Ok(if op == Op::NotFind { V::Bool(true) } else { V::Null }),
            V::Null => return Err("cannot match null".into()),
            s => s.text(),
        };
        self.fuel = self.fuel.saturating_sub(s.len() as u64 / 16);
        if !self.ruby() {
            let hit = r.find(&s);
            return Ok(V::Bool(match op {
                Op::Match => full(&r, &s),
                _ => hit.is_some(),
            }));
        }
        let c = r.captures(&s);
        self.groups = c.as_ref().map_or(vec![], groups);
        let at = c.and_then(|c| c.get(0)).map(|m| s[..m.start()].chars().count() as i64);
        Ok(match op {
            Op::NotFind => V::Bool(at.is_none()),
            _ => at.map_or(V::Null, V::Int),
        })
    }
}

fn groups(c: &regex::Captures) -> Vec<Option<String>> {
    c.iter().map(|g| g.map(|m| m.as_str().to_string())).collect()
}

/// Whether the pattern matches all of the text.
fn full(r: &regex::Regex, s: &str) -> bool {
    match r.find(s) {
        None => false,
        Some(m) if m.start() == 0 && m.end() == s.len() => true,
        // The first match may be a shorter alternative.
        Some(_) => regex::Regex::new(&format!("^(?:{})$", r.as_str())).is_ok_and(|r| r.is_match(s)),
    }
}

/// Compiles a pattern written for Java or Ruby.
pub fn pattern(p: &str, flags: &str) -> Result<Arc<regex::Regex>, String> {
    let mut out = String::new();
    let mut it = p.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('h') => out.push_str("[0-9a-fA-F]"),
            Some('Z') => out.push_str("\\z"),
            Some(c @ ('/' | '"' | '\'' | '`' | '@' | '%' | ':' | ';' | '=' | '!' | ',' | '_' | ' ')) => {
                out.push(c)
            }
            Some(c) => out.extend(['\\', c]),
            None => out.push('\\'),
        }
    }
    let mut b = regex::RegexBuilder::new(&out);
    b.size_limit(1 << 20);
    for f in flags.chars() {
        match f {
            'i' => b.case_insensitive(true),
            'm' => b.dot_matches_new_line(true),
            's' => b.dot_matches_new_line(true),
            'x' => b.ignore_whitespace(true),
            _ => return Err(format!("unknown pattern flag '{f}'")),
        };
    }
    b.build().map(Arc::new).map_err(|e| {
        let e = e.to_string();
        format!("pattern /{p}/: {}", e.lines().last().unwrap_or("not supported"))
    })
}

/// A compiled script from the cache, or else a new one. `kind` tells scripts apart that mean
/// different things in different places.
pub fn compile(
    kind: &'static str,
    source: &str,
    parse: impl FnOnce(&str) -> Result<Script, String>,
) -> Result<Arc<Script>, String> {
    type Cache = parking_lot::Mutex<std::collections::HashMap<(&'static str, String), Arc<Script>>>;
    static CACHE: std::sync::OnceLock<Cache> = std::sync::OnceLock::new();
    let c = CACHE.get_or_init(Default::default);
    if let Some(s) = c.lock().get(&(kind, source.to_string())) {
        return Ok(s.clone());
    }
    if source.len() > 65_535 {
        return Err("scripts may be no longer than 65535 bytes".into());
    }
    let s = Arc::new(parse(source)?);
    let mut c = c.lock();
    // Somebody writes values into scripts instead of using params: start over.
    if c.len() >= 200 {
        c.clear();
    }
    c.insert((kind, source.to_string()), s.clone());
    Ok(s)
}

/// Names in scope while parsing, and the slots behind them.
#[derive(Default)]
struct Scope {
    names: Vec<Vec<(String, usize)>>,
    slots: usize,
}

impl Scope {
    fn find(&self, n: &str) -> Option<usize> {
        self.names.iter().rev().flat_map(|s| s.iter().rev()).find(|(k, _)| k == n).map(|(_, i)| *i)
    }

    fn add(&mut self, n: &str) -> usize {
        let i = self.slots;
        self.slots += 1;
        if self.names.is_empty() {
            self.names.push(vec![]);
        }
        self.names.last_mut().unwrap().push((n.to_string(), i));
        i
    }
}

#[cfg(test)]
mod tests;
