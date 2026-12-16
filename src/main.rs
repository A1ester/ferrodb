#![forbid(unsafe_code)]

use anyhow::{bail, Context, Result};
use ferrodb::{
    cli, pgwire,
    sql::{Database, Engine},
    storage::DEFAULT_CAPACITY,
    web,
};
use std::env;
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

const HELP: &str = "\
FerroDB — embedded SQL database and local Studio

Usage: ferrodb [--cli] [--db FILE] [--cache PAGES] [--order N] [--port PORT] [--pg-port PORT] [--no-browser]
  --upgrade-v1 FILE  Copy a closed v1 database to FILE.v2.db and exit
  --cli          Start the terminal shell instead of Studio
  --db FILE      Database path (default: ferrodb.db beside this executable)
  --work-mem BYTES  Workspace per blocking operator (default: 8388608)
  --cache PAGES  Buffer pool capacity, 1..65536 (default: 64)
  --order N      Maximum children for new B+ trees, 4..128 (default: 6)
  --pg-port PORT Enable trusted loopback PostgreSQL connections (0 for an unused port)
  --port PORT    First loopback port to try (default: 8080)
  --no-browser   Print the Studio URL without opening a browser
  --help         Show these options";

struct Options {
    path: PathBuf,
    cli: bool,
    browser: bool,
    capacity: usize,
    work_mem: usize,
    order: usize,
    port: u16,
    pg_port: Option<u16>,
}

fn options() -> Result<Option<Options>> {
    let mut opt = Options {
        path: env::current_exe()?.with_file_name("ferrodb.db"),
        cli: false,
        browser: true,
        capacity: DEFAULT_CAPACITY,
        work_mem: 8 * 1024 * 1024,
        order: 6,
        port: 8080,
        pg_port: None,
    };
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let flag = arg.to_string_lossy();
        let mut value = || args.next().with_context(|| format!("{flag} needs a value"));
        match flag.as_ref() {
            "--upgrade-v1" => {
                let source = PathBuf::from(value()?);
                let mut name = source.as_os_str().to_owned();
                name.push(".v2.db");
                let output = PathBuf::from(name);
                ferrodb::storage::Pager::upgrade_v1(&source, &output)?;
                println!("Created {}. Open with --db {:?}", output.display(), output);
                return Ok(None);
            }
            "--cli" => opt.cli = true,
            "--no-browser" => opt.browser = false,
            "--db" => opt.path = std::path::absolute(value()?)?,
            "--order" => {
                opt.order = value()?
                    .to_string_lossy()
                    .parse()
                    .context("invalid order")?
            }
            "--pg-port" => {
                opt.pg_port = Some(
                    value()?
                        .to_string_lossy()
                        .parse()
                        .context("invalid PostgreSQL port")?,
                )
            }
            "--port" => opt.port = value()?.to_string_lossy().parse().context("invalid port")?,
            "--work-mem" => {
                opt.work_mem = value()?
                    .to_string_lossy()
                    .parse()
                    .context("invalid work memory")?
            }
            "--cache" => {
                opt.capacity = value()?
                    .to_string_lossy()
                    .parse()
                    .context("invalid cache size")?
            }
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(None);
            }
            _ => bail!("unknown argument {flag}\n{HELP}"),
        }
    }
    if opt.cli && opt.pg_port.is_some() {
        bail!("--pg-port requires server mode. Omit --cli to serve connections.")
    }
    Ok(Some(opt))
}

async fn bind(port: u16) -> Result<TcpListener> {
    for candidate in port..=u16::MAX {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, candidate)).await {
            Ok(listener) => return Ok(listener),
            Err(e) if e.kind() == ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e.into()),
        }
    }
    bail!("no available loopback port starting at {port}")
}

#[tokio::main]
async fn main() -> Result<()> {
    let Some(opt) = options()? else { return Ok(()) };
    let mut db = Database::open(&opt.path, opt.capacity, opt.order)?;
    db.set_work_mem(opt.work_mem)?;
    if opt.cli {
        cli::run(&mut db)?;
        return db.checkpoint();
    }

    let db = Arc::new(Mutex::new(db));
    let engine = Engine::new(db);
    let pg = opt
        .pg_port
        .map(|port| {
            pgwire::listen(engine.clone(), port)
                .with_context(|| format!("cannot listen on PostgreSQL port {port}"))
        })
        .transpose()?;
    let app = web::studio(engine.clone(), opt.order, pg.as_ref());
    let listener = bind(opt.port).await?;
    let url = format!("http://{}/", listener.local_addr()?);
    println!(
        "FerroDB Studio  {url}\nDatabase: {}\nPress Ctrl+C to checkpoint and exit.",
        opt.path.display()
    );
    if let Some(server) = &pg {
        println!(
            "PostgreSQL v3  127.0.0.1:{} (trusted local clients, plain TCP)",
            server.port()
        );
    }
    if opt.browser {
        let _open = tokio::task::spawn_blocking(move || {
            if let Err(err) = webbrowser::open(&url) {
                eprintln!("Open {url} in a browser ({err})");
            }
        });
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            if let Err(e) = tokio::signal::ctrl_c().await {
                eprintln!("Shutdown signal: {e}");
            }
        })
        .await?;
    drop(pg);
    engine.checkpoint()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn occupied_port_falls_forward() -> Result<()> {
        let first = bind(0).await?;
        let port = first.local_addr()?.port();
        let second = bind(port).await?;
        assert!(second.local_addr()?.port() > port);
        assert!(second.local_addr()?.ip().is_loopback());
        Ok(())
    }
}
