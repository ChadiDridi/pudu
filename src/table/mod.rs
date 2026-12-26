//! Queries whose result is a table: ES|QL and SQL. A text becomes a list of commands (`esql`, `sql`),
//! those a plan with types (`bind`), and that is run on the nodes that have the data (`read`, `run`).

pub mod aggs;
pub mod ast;
pub mod bind;
pub mod esql;
pub mod funcs;
pub mod lex;
pub mod plan;
pub mod push;
pub mod read;
pub mod run;
pub mod sql;
pub mod text;
pub mod val;
