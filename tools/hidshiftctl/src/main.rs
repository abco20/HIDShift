use std::env;

macro_rules! println {
    ($($argument:tt)*) => {
        $crate::format::write_stdout_line(format_args!($($argument)*))
    };
}

mod cli;
mod commands;
mod format;
mod json;
mod settings;
mod transport;

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        match error.downcast::<clap::Error>() {
            Ok(error) => error.exit(),
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    commands::run(cli::parse_arguments(env::args().skip(1))?).await
}
