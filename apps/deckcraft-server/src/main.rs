//! `deckcraft-server`: run the live session server (settings from the environment), or
//! `deckcraft-server token --deck D --sub ID --name NAME [--role edit|comment|view] [--ttl SECONDS]`
//! to print a session token signed with `DECKCRAFT_SESSION_SECRET` (for trying it out; the app
//! that signs people in makes them in production).
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

use std::process::ExitCode;

use deckcraft_server::token::{self, Claims};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn mint(args: &[String]) -> Result<String, String> {
    let secret = std::env::var("DECKCRAFT_SESSION_SECRET").map_err(|_| "DECKCRAFT_SESSION_SECRET isn't set")?;
    let need = |n: &str| arg(args, n).ok_or(format!("{n} is needed"));
    let ttl: u64 = arg(args, "--ttl").map_or(Ok(3600), |v| v.parse().map_err(|_| "--ttl takes seconds"))?;
    let claims = Claims {
        deck: need("--deck")?,
        sub: need("--sub")?,
        name: need("--name")?,
        role: arg(args, "--role").unwrap_or_else(|| "edit".into()),
        exp: token::now_secs() + ttl,
        agent: args.iter().any(|a| a == "--agent"),
    };
    if !token::is_deck_id(&claims.deck) || claims.access().is_none() {
        return Err("--deck takes letters, digits, - and _; --role edit, comment or view".into());
    }
    token::sign(&claims, secret.as_bytes())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("token") {
        return match mint(&args) {
            Ok(t) => {
                println!("{t}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("deckcraft-server token: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let level = std::env::var("DECKCRAFT_LOG").ok().and_then(|l| l.parse().ok()).unwrap_or(log::LevelFilter::Info);
    deckcraft_server::init_log(level);
    let cfg = match deckcraft_server::Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("deckcraft-server: {e}");
            return ExitCode::FAILURE;
        }
    };
    let running = match deckcraft_server::serve(cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("deckcraft-server: {e}");
            return ExitCode::FAILURE;
        }
    };
    let (tx, rx) = std::sync::mpsc::channel();
    if let Err(e) = ctrlc::set_handler(move || {
        let _ = tx.send(());
    }) {
        eprintln!("deckcraft-server: can't catch stop signals: {e}");
    }
    let _ = rx.recv();
    log::info!("event=stopping");
    running.stop();
    ExitCode::SUCCESS
}
