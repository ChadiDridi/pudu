//! Takes entries from a list in Redis, or listens to its channels.
//!
//! Logstash takes entries out of the list and then writes them somewhere, so those in between are lost
//! when it stops hard. Here they are moved to a second list until they are stored.

use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use super::{Ctx, Source};
use crate::filters::Opts;
use crate::net::{ClientTls, Conn, TIMEOUT};
use crate::outputs::tls;

/// Moves entries from one list to another, in one step.
const TAKE: &str = "local l = redis.call('lrange', KEYS[1], 0, ARGV[1] - 1)
if #l > 0 then
  redis.call('ltrim', KEYS[1], #l, -1)
  redis.call('rpush', KEYS[2], unpack(l))
end
return l";
/// The largest answer that is taken.
const LARGEST: usize = 512 << 20;

#[derive(PartialEq)]
enum Kind {
    List,
    Channel,
    Pattern,
}

pub struct Redis {
    host: String,
    port: u16,
    tls: Option<ClientTls>,
    user: Option<String>,
    password: Option<String>,
    db: i64,
    key: String,
    kind: Kind,
    count: i64,
    threads: usize,
}

#[derive(Debug, PartialEq)]
enum Reply {
    Text(Vec<u8>),
    Number(i64),
    Nothing,
    List(Vec<Reply>),
}

/// The names of the second lists, so that they are found after a restart.
#[derive(Serialize, Deserialize, Default)]
struct Place {
    id: String,
}

struct Line(BufReader<Conn>);

impl Line {
    fn number(&mut self) -> Result<(u8, String)> {
        let mut l = String::new();
        ensure!((&mut self.0).take(64 << 10).read_line(&mut l)? > 0, "the server hung up");
        let l = l.trim_end();
        ensure!(l.is_char_boundary(1) && !l.is_empty(), "unexpected answer, is this Redis?");
        Ok((l.as_bytes()[0], l[1..].to_string()))
    }

    fn reply(&mut self, depth: usize) -> Result<Reply> {
        let (kind, rest) = self.number()?;
        let n = || rest.parse::<i64>().context("unexpected answer, is this Redis?");
        Ok(match kind {
            b'+' => Reply::Text(rest.into_bytes()),
            b'-' => bail!("{rest}"),
            b':' => Reply::Number(n()?),
            b'$' => match n()? {
                ..0 => Reply::Nothing,
                n => {
                    ensure!(n as usize <= LARGEST, "an entry of {n} bytes is too large");
                    let mut b = vec![0; n as usize + 2];
                    self.0.read_exact(&mut b)?;
                    b.truncate(n as usize);
                    Reply::Text(b)
                }
            },
            b'*' => match n()? {
                ..0 => Reply::Nothing,
                n => {
                    ensure!(depth < 8 && n < 1 << 20, "unexpected answer, is this Redis?");
                    Reply::List((0..n).map(|_| self.reply(depth + 1)).collect::<Result<_>>()?)
                }
            },
            _ => bail!("unexpected answer, is this Redis?"),
        })
    }

    fn say(&mut self, cmd: &[&str]) -> Result<()> {
        let mut b = format!("*{}\r\n", cmd.len());
        for a in cmd {
            b += &format!("${}\r\n{a}\r\n", a.len());
        }
        let c = self.0.get_mut();
        c.write_all(b.as_bytes())?;
        Ok(c.flush()?)
    }

    fn ask(&mut self, cmd: &[&str]) -> Result<Reply> {
        self.say(cmd)?;
        self.reply(0).with_context(|| cmd[0].to_string())
    }

    fn texts(r: Reply) -> Vec<String> {
        let Reply::List(l) = r else { return vec![] };
        let one =
            |r| if let Reply::Text(b) = r { Some(String::from_utf8_lossy(&b).into_owned()) } else { None };
        l.into_iter().filter_map(one).collect()
    }
}

impl Redis {
    pub fn new(o: &mut Opts) -> Result<Redis> {
        o.ignore(&["timeout", "command_map"]);
        ensure!(o.str("path").is_none(), "sockets are not supported, only host and port");
        Ok(Redis {
            host: o.str("host").unwrap_or_else(|| "127.0.0.1".into()),
            port: u16::try_from(o.num("port")?.unwrap_or(6379)).context("bad port")?,
            user: o.str("username"),
            password: o.str("password"),
            db: o.num("db")?.unwrap_or(0),
            key: o.need("key")?,
            kind: match o.need("data_type")?.as_str() {
                "list" => Kind::List,
                "channel" => Kind::Channel,
                "pattern_channel" => Kind::Pattern,
                t => bail!("data_type => {t}: expected list, channel or pattern_channel"),
            },
            count: o.num("batch_count")?.unwrap_or(125).clamp(1, 5000),
            threads: o.num("threads")?.unwrap_or(1).clamp(1, 64) as usize,
            tls: tls(o, false)?,
        })
    }

    fn open(&self) -> Result<Line> {
        let at = || format!("redis {}:{}", self.host, self.port);
        let c = Conn::connect(&self.host, self.port, self.tls.as_ref()).with_context(at)?;
        let mut l = Line(BufReader::new(c));
        match (&self.user, &self.password) {
            (Some(u), Some(p)) => drop(l.ask(&["AUTH", u, p]).with_context(at)?),
            (None, Some(p)) => drop(l.ask(&["AUTH", p]).with_context(at)?),
            _ => {}
        }
        if self.db != 0 {
            l.ask(&["SELECT", &self.db.to_string()]).with_context(at)?;
        }
        Ok(l)
    }

    fn list(&self, ctx: &Arc<Ctx>, aside: &str) -> Result<()> {
        let mut l = self.open()?;
        // Entries that are stored, and those of them that are known to the server.
        let stored = Arc::new(AtomicU64::new(0));
        let mut gone = 0;
        let hand_on = |entries: Vec<String>| {
            let n = entries.len() as u64;
            let events = entries.into_iter().flat_map(|e| ctx.codec.whole(e)).collect();
            let stored = stored.clone();
            let ack = move || {
                stored.fetch_add(n, Ordering::AcqRel);
            };
            ctx.send(events, Some(Box::new(ack)))
        };
        // What was not stored when this ended the last time.
        let mut at = 0;
        loop {
            let old = Line::texts(l.ask(&[
                "LRANGE",
                aside,
                &at.to_string(),
                &(at + self.count - 1).to_string(),
            ])?);
            if old.is_empty() {
                break;
            }
            at += old.len() as i64;
            if !hand_on(old) {
                return Ok(());
            }
        }
        loop {
            let done = stored.load(Ordering::Acquire);
            if done > gone {
                l.ask(&["LTRIM", aside, &(done - gone).to_string(), "-1"])?;
                gone = done;
            }
            if ctx.stopping() {
                return Ok(());
            }
            let new = Line::texts(l.ask(&["EVAL", TAKE, "2", &self.key, aside, &self.count.to_string()])?);
            if new.is_empty() {
                std::thread::sleep(Duration::from_millis(100));
            } else if !hand_on(new) {
                return Ok(());
            }
        }
    }

    fn listen(&self, ctx: &Arc<Ctx>) -> Result<()> {
        let mut l = self.open()?;
        l.ask(&[if self.kind == Kind::Channel { "SUBSCRIBE" } else { "PSUBSCRIBE" }, &self.key])?;
        let mut quiet = false;
        while !ctx.stopping() {
            // Nothing may come for a long time. An answer to this says that somebody is there.
            l.0.get_ref().tcp().set_read_timeout(Some(Duration::from_millis(500)))?;
            let mut waited = 0;
            while l.0.buffer().is_empty() {
                match l.0.fill_buf() {
                    Ok(b) => {
                        ensure!(!b.is_empty(), "the server hung up");
                        break;
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        if ctx.stopping() {
                            return Ok(());
                        }
                        waited += 1;
                        if waited % 60 == 0 {
                            ensure!(!quiet, "the server does not answer");
                            quiet = true;
                            l.say(&["PING"])?;
                        }
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            quiet = false;
            l.0.get_ref().tcp().set_read_timeout(Some(TIMEOUT))?;
            let mut m = Line::texts(l.reply(0)?);
            let is_message = matches!(m.first().map(String::as_str), Some("message" | "pmessage"));
            if let (true, Some(text)) = (is_message, m.pop()) {
                if !ctx.send(ctx.codec.whole(text), None) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn work(&self, ctx: &Arc<Ctx>, id: &str, n: usize) {
        // The braces keep both lists on the same server of a cluster.
        let key = &self.key;
        let aside = if key.contains('{') {
            format!("{key}:pudu:{id}:{n}")
        } else {
            format!("{{{key}}}:pudu:{id}:{n}")
        };
        ctx.insist(|| match self.kind {
            Kind::List => self.list(ctx, &aside),
            _ => self.listen(ctx),
        });
    }
}

impl Source for Redis {
    fn identity(&self) -> String {
        format!("{}:{}/{}/{}", self.host, self.port, self.db, self.key)
    }

    fn codec(&self) -> &'static str {
        "json"
    }

    fn run(self: Box<Self>, ctx: Arc<Ctx>) {
        let mut p: Place = ctx.load().unwrap_or_default();
        if p.id.is_empty() && self.kind == Kind::List {
            match crate::security::secret::<9>() {
                Ok(b) => p.id = crate::snapshots::store::digest(&b)[..12].into(),
                Err(e) => return ctx.warn(&e),
            }
            ctx.save(&p);
        }
        let threads = if self.kind == Kind::List { self.threads } else { 1 };
        std::thread::scope(|s| {
            for n in 0..threads {
                let (me, ctx, id) = (&self, &ctx, &p.id);
                s.spawn(move || me.work(ctx, id, n));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let mut line = Line(BufReader::new(Conn::accept(l.accept().unwrap().0, None).unwrap()));
        c.write_all(b"*3\r\n$3\r\na\r\n\r\n:5\r\n*-1\r\n-ERR no\r\nHTTP/1.1 400\r\n").unwrap();
        let r = line.reply(0).unwrap();
        assert_eq!(r, Reply::List(vec![Reply::Text(b"a\r\n".to_vec()), Reply::Number(5), Reply::Nothing]));
        assert_eq!(line.reply(0).unwrap_err().to_string(), "ERR no");
        assert!(line.reply(0).unwrap_err().to_string().contains("is this Redis"));
        drop(c);
        assert!(line.reply(0).unwrap_err().to_string().contains("hung up"));
    }
}
