use std::env;
use std::path::PathBuf;
use std::process;

use reer_core::Error;
use reer_core::Result;
use reer_core::socket::default_socket_path;
use reerd::daemon;

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut socket = default_socket_path();
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" | "-s" => {
                let path = args
                    .next()
                    .ok_or_else(|| Error::InvalidArgument(format!("missing path after {arg}")))?;
                socket = PathBuf::from(path);
            }
            "--help" | "-h" => {
                println!("reerd — reer audio daemon\n\nUSAGE:\n    reerd [--socket <PATH>]");
                return Ok(());
            }
            other => {
                return Err(Error::InvalidArgument(format!(
                    "unexpected argument: {other}"
                )));
            }
        }
    }

    eprintln!("reerd listening on {}", socket.display());
    daemon::run(&socket)
}
