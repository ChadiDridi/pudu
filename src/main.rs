use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use pudu::config::Config;

#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

const HELP: &str = "\
pudu - search, log pipelines and a web UI in one small binary

USAGE
  pudu [serve] [options]           start the server
      --config <file>              settings (default: pudu.toml if it exists)
      --data <dir>                 where to keep the data (default: data)
      --listen <addr:port>         default: 127.0.0.1:9200
      --pipeline <file>            run a Logstash-syntax pipeline, can be repeated
  pudu pipeline check <file>...    look for mistakes in pipeline files
  pudu pipeline test <file>        run the filters on standard input, print the events
  pudu hash-password               read a password, print its hash for pudu.toml
  pudu --version | --help

The web UI is at http://127.0.0.1:9200/_ui/
";

/// `mi_option_purge_delay` in mimalloc.h: milliseconds until unused memory goes back to the
/// system. The default of one second keeps a peak around for much longer than it lasts.
const PURGE_DELAY: i32 = 15;

/// What pipelines find around them when no server runs.
fn env() -> Result<pudu::filters::Env> {
    let p = std::path::Path::new("pudu.toml");
    let cfg = if p.is_file() { Config::load(p)? } else { Config::default() };
    Ok(pudu::filters::Env { geoip: cfg.data.join("geoip"), ..Default::default() })
}

fn main() -> Result<()> {
    let small = pudu::config::available_memory() < 512 << 20;
    // SAFETY: only sets a number in the allocator's option table; no other thread runs yet.
    // `_default` leaves a value from the environment (MIMALLOC_PURGE_DELAY) alone.
    unsafe { libmimalloc_sys::mi_option_set_default(PURGE_DELAY, if small { 0 } else { 10 }) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a[..] {
        ["--help" | "-h" | "help", ..] => print!("{HELP}"),
        ["--version" | "-V", ..] => println!("pudu {}", env!("CARGO_PKG_VERSION")),
        ["hash-password"] => {
            eprint!("Password: ");
            let mut s = String::new();
            std::io::stdin().read_line(&mut s)?;
            let s = s.trim_end_matches(['\r', '\n']);
            if s.len() < 8 {
                bail!("use at least 8 characters");
            }
            println!("{}", pudu::auth::hash(s)?);
        }
        ["pipeline", "check", ref files @ ..] if !files.is_empty() => {
            for f in files {
                pudu::pipeline::check(&std::fs::read_to_string(f).with_context(|| f.to_string())?, &env()?)
                    .with_context(|| f.to_string())?;
                println!("{f}: ok");
            }
        }
        ["pipeline", "test", f] => {
            let text = std::fs::read_to_string(f).with_context(|| f.to_string())?;
            pudu::pipeline::test_run(&text, std::io::stdin().lock(), &env()?)
                .with_context(|| f.to_string())?;
        }
        ["serve", ref rest @ ..] => serve(rest)?,
        ref rest if rest.first().is_none_or(|a| a.starts_with("--")) => serve(rest)?,
        _ => {
            eprint!("{HELP}");
            std::process::exit(2);
        }
    }
    Ok(())
}

fn serve(args: &[&str]) -> Result<()> {
    let mut opts: Vec<(&str, &str)> = Vec::new();
    for c in args.chunks(2) {
        match c {
            [k @ ("--config" | "--data" | "--listen" | "--pipeline"), v] => opts.push((k, v)),
            [k @ ("--config" | "--data" | "--listen" | "--pipeline")] => bail!("{k} needs a value"),
            c => bail!("unknown option {}, see pudu --help", c[0]),
        }
    }
    let file = opts.iter().find(|o| o.0 == "--config").map(|o| PathBuf::from(o.1));
    let mut cfg = match file.or_else(|| Some(PathBuf::from("pudu.toml")).filter(|p| p.exists())) {
        Some(p) => Config::load(&p)?,
        None => Config::default(),
    };
    for (k, v) in opts {
        match k {
            "--data" => cfg.data = v.into(),
            "--listen" => cfg.listen = v.into(),
            "--pipeline" => cfg.pipelines.push(v.into()),
            _ => {}
        }
    }
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(4);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .max_blocking_threads(32)
        // Deeply nested queries and scripts need some. It only takes memory if it is used.
        .thread_stack_size(if cfg!(debug_assertions) { 16 << 20 } else { 4 << 20 })
        .enable_all()
        .build()?;
    let end = rt.block_on(async {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        let data = cfg.data.display().to_string();
        let s = pudu::server::start(cfg).await?;
        let scheme = if s.https { "https" } else { "http" };
        eprintln!(
            "pudu {} on {scheme}://{} (UI: {scheme}://{}/_ui/), data in {data}",
            env!("CARGO_PKG_VERSION"),
            s.addr,
            s.addr
        );
        let broken = tokio::select! {
            _ = tokio::signal::ctrl_c() => None,
            _ = term.recv() => None,
            b = s.broken() => Some(b),
        };
        eprintln!("stopping");
        s.stop().await;
        match broken {
            // Whatever started this server can try again, for instance when there is space.
            Some(b) => bail!("this node cannot go on: {b}"),
            None => Ok(()),
        }
    });
    // Everything is stored. What still runs is of no use to anybody.
    rt.shutdown_timeout(std::time::Duration::from_secs(5));
    end
}
