use std::env;
use std::process;

use reer_core::Result;
use reer_core::client;
use reer_core::protocol::Response;

use crate::cli::Action;

mod cli;
mod waybar;

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        process::exit(1);
    }
}

fn run() -> Result<()> {
    match cli::parse_args(env::args().skip(1))? {
        Action::Help => {
            println!("{}", cli::help_text());
            Ok(())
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
