use clap::Parser;

#[derive(Parser)]
#[command(name = "mycelium", about = "Rust rewrite of coolthor/musubi: deterministic concept co-occurrence graph over turso and rhizome")]
struct Cli {}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _cli = Cli::parse();
    Ok(())
}
