use std::io::Write;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use afar::bootstrap::{self, Advertisement, SessionInfo};
use afar::client::{self, Ending};
use afar::server::{self, Listener};

const SESSION_ENV: &str = "AFAR_SESSION";

#[derive(Parser)]
#[command(
    name = "afar",
    version,
    about = "A remote shell that roams and stays responsive on slow links",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Where to connect, as accepted by ssh: host or user@host
    destination: Option<String>,

    /// Command used to reach the remote host
    #[arg(long, default_value = "ssh")]
    ssh: String,

    /// Command that starts the afar server on the remote host
    #[arg(long, default_value = "afar server")]
    server: String,
}

#[derive(Subcommand)]
enum Command {
    /// Start a session server and print how to connect to it (run by the client over ssh)
    Server {
        /// UDP port or LOW:HIGH range to listen on
        #[arg(short, long, default_value_t = default_port_range())]
        port: String,

        /// Stay attached to the terminal that started the server
        #[arg(long)]
        foreground: bool,
    },
    /// Connect to a running server described by the AFAR_SESSION environment variable
    Connect,
}

fn default_port_range() -> String {
    let range = server::DEFAULT_PORT_RANGE;
    format!("{}:{}", range.start(), range.end())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Server { port, foreground }) => run_server(&port, foreground),
        Some(Command::Connect) => {
            let line =
                std::env::var(SESSION_ENV).with_context(|| format!("{SESSION_ENV} is not set"))?;
            let session = Advertisement::parse(&line)?.into_session("127.0.0.1")?;
            run_client(session)
        }
        None => {
            let Some(destination) = cli.destination else {
                bail!("missing destination, try: afar user@host");
            };
            let session = bootstrap::launch(&destination, &cli.ssh, &cli.server)?;
            run_client(session)
        }
    }
}

fn run_server(port: &str, foreground: bool) -> Result<()> {
    let advertised_ip = std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|value| bootstrap::server_ip_from_ssh_connection(&value));
    let listener = Listener::bind(advertised_ip, server::parse_port_range(port)?)?;

    let mut stdout = std::io::stdout().lock();
    writeln!(
        stdout,
        "{}",
        listener.advertisement(advertised_ip)?.to_line()
    )?;
    stdout.flush()?;
    drop(stdout);

    if !foreground {
        detach_from_parent()?;
    }
    runtime()?.block_on(server::serve(listener, server::login_shell()))
}

fn run_client(session: SessionInfo) -> Result<()> {
    match runtime()?.block_on(client::run(session))? {
        Ending::SessionEnded => eprintln!("afar: session ended"),
        Ending::Quit => eprintln!("afar: session closed"),
        Ending::QuitWhileOffline => eprintln!(
            "afar: quit while disconnected, the session may still be running on the server"
        ),
        Ending::Replaced => eprintln!("afar: another client took over this session"),
    }
    Ok(())
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

fn detach_from_parent() -> Result<()> {
    unsafe {
        match libc::fork() {
            -1 => bail!("fork failed: {}", std::io::Error::last_os_error()),
            0 => {}
            _ => libc::_exit(0),
        }
        if libc::setsid() == -1 {
            bail!("setsid failed: {}", std::io::Error::last_os_error());
        }
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null == -1 {
            bail!("cannot open /dev/null: {}", std::io::Error::last_os_error());
        }
        for fd in 0..=2 {
            libc::dup2(null, fd);
        }
        if null > 2 {
            libc::close(null);
        }
    }
    Ok(())
}
