//! Binário opcional do Agent CobaltDeck.

use cobaltdeck::agent::{run, Options};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        println!("{}", cobaltdeck::agent::help_text());
        return;
    }
    let options = match Options::parse_from(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
    if let Err(error) = run(options).await {
        eprintln!("cobaltdeck-agent: {error}");
        std::process::exit(1);
    }
}
