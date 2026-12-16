use std::io;
use std::process;

use luwe_compositor::app::{App, AppConfig};
use luwe_compositor::startup::{read_credential, StartupEnv};

fn main() {
    process::exit(run());
}

fn run() -> i32 {
    let env = match StartupEnv::from_env() {
        Ok(env) => env,
        Err(error) => {
            eprintln!("luwe-compositor: {error}");
            return 2;
        }
    };
    let credential = match read_credential(io::stdin().lock()) {
        Ok(credential) => credential,
        Err(error) => {
            eprintln!("luwe-compositor: {error}");
            return 2;
        }
    };
    let config = AppConfig {
        env,
        credential,
        session_uid: nix::unistd::geteuid().as_raw(),
    };
    let mut app = match App::start(config) {
        Ok(app) => app,
        Err(error) => {
            eprintln!("luwe-compositor: {error}");
            return 1;
        }
    };
    match app.run() {
        Ok(()) => {
            eprintln!("luwe-compositor: stopped");
            0
        }
        Err(error) => {
            eprintln!("luwe-compositor: {error}");
            1
        }
    }
}
