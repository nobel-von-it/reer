use std::env;
use std::process;

use reer::cli::{self, Action};
use reer::client;
use reer::daemon;
use reer::protocol::Response;
use reer::waybar;

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        process::exit(1);
    }
}

fn run() -> reer::Result<()> {
    match cli::parse_args(env::args().skip(1))? {
        Action::Help => {
            println!("{}", cli::help_text());
            Ok(())
        }
        Action::Daemon { socket } => {
            eprintln!("reer daemon listening on {}", socket.display());
            daemon::run(&socket)
        }
        Action::Send { socket, command } => match client::send_command(&socket, &command)? {
            Response::Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
                Ok(())
            }
            Response::Err(msg) => {
                eprintln!("error: {msg}");
                process::exit(1);
            }
        },
        Action::Waybar {
            socket,
            once,
            max_len,
            print_config,
        } => {
            if print_config {
                print!("{}", waybar::config_snippet());
            } else if once {
                waybar::run_once(&socket, max_len)?;
            } else {
                waybar::run_stream(&socket, max_len)?;
            }
            Ok(())
        }
    }
}
