use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use s3player_core::p2p::iroh::SecretKey;
use s3player_core::p2p::{parse_secret_key, secret_key_to_string};

use crate::p2p::P2pConfig;

/// Every setting also reads from its environment variable; a `.env` in the
/// working directory is loaded first.
#[derive(Parser)]
#[command(
    name = "s3player",
    version,
    about = "Password-gated player for S3-hosted radio recordings"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Run the web server
    Server(ServerArgs),
    /// Index audio files from S3 into Postgres (one-shot)
    Index(IndexArgs),
    /// Print a new P2P secret key for `server --p2p`, and its endpoint ID
    P2pKeygen,
}

#[derive(Args)]
pub struct ServerArgs {
    /// Bind address
    #[arg(long, env = "SERVER_HOST", default_value = "127.0.0.1")]
    pub host: String,

    /// Bind port
    #[arg(long, env = "SERVER_PORT", default_value_t = 8000)]
    pub port: u16,

    /// Single password protecting the app
    #[arg(long, env = "SITE_PASSWORD", hide_env_values = true)]
    pub site_password: String,

    #[command(flatten)]
    pub p2p: P2pArgs,

    #[command(flatten)]
    pub s3: S3Args,

    #[command(flatten)]
    pub db: DbArgs,
}

/// Experimental: also serve over iroh, where the server is reached by its
/// endpoint ID and needs no public address. Off unless `--p2p` is given; the
/// other settings are only read then. Clients sign in with the site password
/// as they do over a URL.
#[derive(Args)]
pub struct P2pArgs {
    /// Also serve over iroh (experimental)
    #[arg(long = "p2p", env = "P2P_ENABLED")]
    pub enabled: bool,

    /// The server's iroh secret key, from `s3player p2p-keygen`
    #[arg(long, env = "P2P_SECRET_KEY", hide_env_values = true)]
    pub p2p_secret_key: Option<String>,

    /// Fixed UDP port for iroh instead of a random one
    // Text, parsed in `config`: clap would reject a bad or empty value here
    // even with P2P off, and an empty `P2P_PORT=` is how an env file leaves
    // it unset.
    #[arg(long, env = "P2P_PORT")]
    pub p2p_port: Option<String>,
}

impl P2pArgs {
    /// The P2P settings, `None` when it is off. Enabling it without a valid
    /// key is an error: the key's public half is the server's address, so a
    /// new one on every start would leave clients dialing the old one.
    pub fn config(&self) -> anyhow::Result<Option<P2pConfig>> {
        if !self.enabled {
            return Ok(None);
        }
        let secret_key = self
            .p2p_secret_key
            .as_deref()
            .context(
                "--p2p needs --p2p-secret-key (P2P_SECRET_KEY); make one with `s3player p2p-keygen`",
            )
            .and_then(|key| parse_secret_key(key).context("--p2p-secret-key (P2P_SECRET_KEY)"))?;
        let port = self
            .p2p_port
            .as_deref()
            .filter(|port| !port.is_empty())
            .map(|port| {
                port.parse::<u16>()
                    .with_context(|| format!("--p2p-port (P2P_PORT): '{port}' is not a port"))
            })
            .transpose()?;
        Ok(Some(P2pConfig {
            secret_key,
            port,
            relay: true,
        }))
    }
}

/// The output of `s3player p2p-keygen`: lines to paste into the server's
/// environment.
pub fn p2p_keygen() -> String {
    let key = SecretKey::generate();
    format!(
        "# Endpoint ID of this key, to enter in the app: {}\nP2P_SECRET_KEY={}\n",
        key.public(),
        secret_key_to_string(&key)
    )
}

#[derive(Args)]
pub struct IndexArgs {
    /// Overwrite existing episode rows (show_id, aired_on, time_slot, title,
    /// chapters) from S3 metadata. Default leaves already-indexed episodes untouched.
    #[arg(long)]
    pub overwrite: bool,

    #[command(flatten)]
    pub s3: S3Args,

    #[command(flatten)]
    pub db: DbArgs,
}

#[derive(Args)]
pub struct S3Args {
    /// S3-compatible endpoint URL
    #[arg(long, env = "S3_ENDPOINT")]
    pub s3_endpoint: String,

    /// Bucket containing the recordings
    #[arg(long, env = "S3_BUCKET")]
    pub s3_bucket: String,

    /// Region for the S3 client
    #[arg(long, env = "S3_REGION")]
    pub s3_region: String,

    #[arg(long, env = "S3_ACCESS_KEY_ID", hide_env_values = true)]
    pub s3_access_key_id: String,

    #[arg(long, env = "S3_SECRET_ACCESS_KEY", hide_env_values = true)]
    pub s3_secret_access_key: String,
}

/// Either `DATABASE_URL`, or all five `POSTGRES_*` pieces (handy when they are
/// injected separately from a Kubernetes ConfigMap/Secret).
#[derive(Args)]
pub struct DbArgs {
    /// Postgres URL (postgres://…)
    #[arg(long, env = "DATABASE_URL", hide_env_values = true, required_unless_present_all = ["postgres_host", "postgres_port", "postgres_user", "postgres_password", "postgres_database"])]
    pub database_url: Option<String>,

    #[arg(long, env = "POSTGRES_HOST")]
    pub postgres_host: Option<String>,

    #[arg(long, env = "POSTGRES_PORT")]
    pub postgres_port: Option<u16>,

    #[arg(long, env = "POSTGRES_USER")]
    pub postgres_user: Option<String>,

    #[arg(long, env = "POSTGRES_PASSWORD", hide_env_values = true)]
    pub postgres_password: Option<String>,

    #[arg(long, env = "POSTGRES_DATABASE")]
    pub postgres_database: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    const S3_FLAGS: &[&str] = &[
        "--s3-endpoint=http://s3",
        "--s3-bucket=b",
        "--s3-region=r",
        "--s3-access-key-id=k",
        "--s3-secret-access-key=s",
    ];

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(["s3player"].iter().chain(args).chain(S3_FLAGS))
    }

    #[test]
    fn server_flags() {
        let cli = parse(&[
            "server",
            "--host=0.0.0.0",
            "--port=9001",
            "--site-password=pw",
            "--database-url=postgres://x",
        ])
        .unwrap();
        let Commands::Server(args) = cli.command else {
            panic!("expected server");
        };
        assert_eq!(
            (args.host.as_str(), args.port, args.site_password.as_str()),
            ("0.0.0.0", 9001, "pw")
        );
        assert_eq!(args.s3.s3_endpoint, "http://s3");
        assert_eq!(args.s3.s3_bucket, "b");
        assert_eq!(args.db.database_url.as_deref(), Some("postgres://x"));
        assert!(
            parse(&[
                "server",
                "--port=nope",
                "--site-password=pw",
                "--database-url=x"
            ])
            .is_err()
        );
    }

    fn server_p2p(args: &[&str]) -> P2pArgs {
        let base = ["server", "--site-password=pw", "--database-url=x"];
        let args: Vec<&str> = base.into_iter().chain(args.iter().copied()).collect();
        let Commands::Server(args) = parse(&args).unwrap().command else {
            panic!("expected server");
        };
        args.p2p
    }

    #[test]
    fn p2p_is_off_unless_asked_for() {
        assert!(server_p2p(&[]).config().unwrap().is_none());
        // Its other settings are not even read then.
        let ignored = server_p2p(&["--p2p-secret-key=nope", "--p2p-port=nope"]);
        assert!(ignored.config().unwrap().is_none());
        // An env file's `P2P_PORT=` among them.
        assert!(server_p2p(&["--p2p-port="]).config().unwrap().is_none());
    }

    #[test]
    fn p2p_needs_a_valid_key() {
        let key = format!("--p2p-secret-key={}", "01".repeat(32));
        let config = server_p2p(&["--p2p", &key, "--p2p-port=4433"])
            .config()
            .unwrap()
            .expect("enabled");
        assert_eq!(
            config.secret_key.public(),
            SecretKey::from_bytes(&[1; 32]).public()
        );
        assert_eq!(config.port, Some(4433));
        assert!(config.relay);
        // No port, or an empty one, leaves it to iroh.
        for args in [vec!["--p2p", &key], vec!["--p2p", &key, "--p2p-port="]] {
            assert_eq!(server_p2p(&args).config().unwrap().unwrap().port, None);
        }

        for (args, needle) in [
            (vec!["--p2p"], "--p2p needs --p2p-secret-key"),
            (
                vec!["--p2p", "--p2p-secret-key=short"],
                "not a valid secret key",
            ),
            (vec!["--p2p", &key, "--p2p-port=70000"], "is not a port"),
        ] {
            let error = match server_p2p(&args).config() {
                Ok(_) => panic!("{args:?} was accepted"),
                Err(e) => format!("{e:#}"),
            };
            assert!(error.contains(needle), "{args:?}: {error}");
        }
    }

    #[test]
    fn keygen_prints_a_key_and_the_id_it_belongs_to() {
        assert!(matches!(
            Cli::try_parse_from(["s3player", "p2p-keygen"])
                .unwrap()
                .command,
            Commands::P2pKeygen
        ));
        let out = p2p_keygen();
        let (comment, key) = out.trim_end().split_once('\n').unwrap();
        let key = parse_secret_key(key.strip_prefix("P2P_SECRET_KEY=").unwrap()).unwrap();
        assert!(comment.starts_with('#'));
        assert!(comment.ends_with(&key.public().to_string()));
        assert_ne!(out, p2p_keygen());
    }

    #[test]
    fn index_flags_and_postgres_pieces() {
        let pieces = [
            "--postgres-host=h",
            "--postgres-port=5432",
            "--postgres-user=u",
            "--postgres-password=p",
            "--postgres-database=d",
        ];
        let args: Vec<&str> = ["index", "--overwrite"].into_iter().chain(pieces).collect();
        let Commands::Index(args) = parse(&args).unwrap().command else {
            panic!("expected index");
        };
        assert!(args.overwrite);
        assert_eq!(args.db.database_url, None);
        assert_eq!(args.db.postgres_port, Some(5432));
        assert_eq!(args.db.postgres_database.as_deref(), Some("d"));
    }
}
