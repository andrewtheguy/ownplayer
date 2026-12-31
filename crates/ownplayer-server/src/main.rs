mod assets;
mod audio;
mod auth;
mod cli;
mod db;
mod error;
mod indexer;
mod p2p;
mod player;
mod s3;
mod server;
mod show_metadata;
mod shows;
mod status;
mod summaries;
#[cfg(test)]
mod test_support;
mod uploads;

use clap::Parser;
use cli::{Cli, Commands};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // A missing .env is fine; settings then come from the real environment.
    let _ = dotenvy::dotenv();
    // iroh and its mDNS report every span and packet at info, through
    // `tracing`'s log bridge: with P2P on that is several lines a packet.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(
        "info,sqlx::postgres::notice=warn,iroh=warn,tracing::span=warn,swarm_discovery=warn",
    ))
    .init();

    match Cli::parse().command {
        Commands::Server(args) => {
            // Before anything connects: a bad setting stops the server here.
            let p2p = args.p2p.config()?;
            let uploads = args.uploads.build()?;
            let pool = db::connect(&args.db).await?;
            let s3 = args.s3.build();
            let state = server::AppState::new(pool, s3, uploads, &args.site_password);
            server::serve(state, &args.host, args.port, p2p).await
        }
        Commands::P2pKeygen => {
            print!("{}", cli::p2p_keygen());
            Ok(())
        }
        Commands::Index(args) => {
            let pool = db::connect(&args.db).await?;
            let s3 = args.s3.build();
            let result = indexer::run(&pool, &s3, args.overwrite).await;
            pool.close().await;
            result
        }
    }
}
